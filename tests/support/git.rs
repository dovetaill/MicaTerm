#[path = "bare_repo.rs"]
mod bare_repo;
#[path = "http1.rs"]
mod http1;

use std::{net::SocketAddr, sync::Arc, time::Duration};

use bare_repo::BareRepo;
use bytes::Bytes;
use http::{Request, Response, header};
use mica_term_gpui::sync::git_pack::{PKT_FLUSH, encode_pkt_line};
use parking_lot::Mutex;
use russh::{Channel, ChannelId, keys, server};
use tokio::{
    net::{TcpListener, TcpStream},
    runtime::Runtime,
    sync::oneshot,
    task::{JoinHandle, JoinSet},
};

pub fn key() -> keys::PrivateKey {
    keys::PrivateKey::random(&mut keys::key::safe_rng(), keys::Algorithm::Ed25519).unwrap()
}

pub struct SshKeys {
    pub host: keys::PrivateKey,
    pub authorized: Option<keys::PublicKey>,
}

#[derive(Default)]
pub struct HttpTraffic {
    pub public: bool,
    pub pack_bytes: usize,
}

pub struct Listener {
    pub addr: SocketAddr,
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl Listener {
    fn start<F: Future<Output = ()> + Send + 'static>(
        runtime: &Runtime,
        accept: impl Fn(TcpStream) -> F + Send + 'static,
    ) -> Self {
        let listener = runtime.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, mut stopped) = oneshot::channel();
        let task = runtime.spawn(async move {
            let mut sessions = JoinSet::new();
            loop {
                tokio::select! {
                    _ = &mut stopped => break,
                    result = sessions.join_next(), if !sessions.is_empty() => result.unwrap().unwrap(),
                    client = listener.accept() => { sessions.spawn(accept(client.unwrap().0)); }
                }
            }
            sessions.join_all().await;
        });
        Self { addr, stop, task }
    }

    pub fn stop(self, runtime: &Runtime) {
        self.stop.send(()).unwrap();
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), self.task)
                .await
                .unwrap()
                .unwrap()
        });
    }
}

fn advertise(repo: &BareRepo, service: &str) -> Vec<u8> {
    repo.git(&[service, "--stateless-rpc", "--advertise-refs", "."], b"")
}

fn rpc(repo: &BareRepo, service: &str, request: &[u8]) -> Vec<u8> {
    repo.run(&[service, "--stateless-rpc", "."], request).stdout
}

struct SshPeer {
    repo: Arc<BareRepo>,
    authorized: Option<keys::PublicKey>,
    service: &'static str,
    request: Vec<u8>,
}

impl server::Handler for SshPeer {
    type Error = anyhow::Error;

    async fn auth_publickey(
        &mut self,
        user: &str,
        key: server::VerifiedPublicKey<'_>,
    ) -> anyhow::Result<server::Auth> {
        Ok(
            if user == "git"
                && self
                    .authorized
                    .as_ref()
                    .is_some_and(|k| k.key_data() == key.public_key.key_data())
            {
                server::Auth::Accept
            } else {
                server::Auth::reject()
            },
        )
    }

    async fn channel_open_session(
        &mut self,
        _: Channel<server::Msg>,
        reply: server::ChannelOpenHandle,
        _: &mut server::Session,
    ) -> anyhow::Result<()> {
        reply.accept().await;
        Ok(())
    }

    async fn exec_request(
        &mut self,
        id: ChannelId,
        cmd: &[u8],
        session: &mut server::Session,
    ) -> anyhow::Result<()> {
        self.service = match cmd {
            b"git-upload-pack '/Org/It'\\''s Mine.git'" => "upload-pack",
            b"git-receive-pack '/Org/It'\\''s Mine.git'" => "receive-pack",
            _ => anyhow::bail!(
                "unexpected Git SSH command {:?}",
                String::from_utf8_lossy(cmd)
            ),
        };
        session.channel_success(id)?;
        session.data(id, advertise(&self.repo, self.service))?;
        Ok(())
    }

    async fn data(
        &mut self,
        _: ChannelId,
        data: &[u8],
        _: &mut server::Session,
    ) -> anyhow::Result<()> {
        self.request.extend_from_slice(data);
        Ok(())
    }

    async fn channel_eof(
        &mut self,
        id: ChannelId,
        session: &mut server::Session,
    ) -> anyhow::Result<()> {
        if self.request != PKT_FLUSH {
            session.data(id, rpc(&self.repo, self.service, &self.request))?;
        }
        session.exit_status_request(id, 0)?;
        session.eof(id)?;
        session.close(id)?;
        Ok(())
    }
}

pub fn git_ssh(runtime: &Runtime, keys: Arc<Mutex<SshKeys>>) -> Listener {
    let repo = Arc::new(BareRepo::new());
    Listener::start(runtime, move |stream| {
        let keys = keys.lock();
        let config = server::Config {
            keys: vec![keys.host.clone()],
            auth_rejection_time: Duration::ZERO,
            ..Default::default()
        };
        let peer = SshPeer {
            repo: repo.clone(),
            authorized: keys.authorized.clone(),
            service: "",
            request: vec![],
        };
        async move {
            let result = async {
                server::run_stream(Arc::new(config), stream, peer)
                    .await?
                    .await
            }
            .await;
            if let Err(err) = result {
                // Rejecting a first or changed host key disconnects during the handshake.
                assert!(
                    matches!(
                        err.downcast_ref::<russh::Error>(),
                        Some(russh::Error::Disconnect | russh::Error::IO(_))
                    ) || err.downcast_ref::<std::io::Error>().is_some(),
                    "{err:#}"
                );
            }
        }
    })
}

pub fn git_http(runtime: &Runtime, traffic: Arc<Mutex<HttpTraffic>>) -> (Listener, Arc<BareRepo>) {
    let repo = Arc::new(BareRepo::new());
    let remote = repo.clone();
    let handler = Arc::new(move |req: Request<Bytes>| {
        let response = if req.uri().path() == "/api/v3/repos/org/repo" {
            assert_eq!(req.headers()[header::AUTHORIZATION], "Bearer token");
            http1::reply(
                200,
                if traffic.lock().public {
                    r#"{"private":false}"#
                } else {
                    r#"{"private":true}"#
                },
            )
        } else {
            assert_eq!(
                req.headers()[header::AUTHORIZATION],
                "Basic eC1hY2Nlc3MtdG9rZW46dG9rZW4="
            );
            let (service, discovery) = match (
                req.method().as_str(),
                req.uri().path_and_query().unwrap().as_str(),
            ) {
                ("GET", "/org/repo.git/info/refs?service=git-upload-pack") => ("upload-pack", true),
                ("GET", "/org/repo.git/info/refs?service=git-receive-pack") => {
                    ("receive-pack", true)
                }
                ("POST", "/org/repo.git/git-upload-pack") => ("upload-pack", false),
                ("POST", "/org/repo.git/git-receive-pack") => ("receive-pack", false),
                other => panic!("unexpected Git HTTP request {other:?}"),
            };
            let (body, kind) = if discovery {
                let mut ad =
                    encode_pkt_line(format!("# service=git-{service}\n").as_bytes()).unwrap();
                ad.extend(PKT_FLUSH);
                ad.extend(advertise(&repo, service));
                (ad, "advertisement")
            } else {
                if service == "receive-pack" {
                    let offset = req.body().windows(4).position(|w| w == b"PACK").unwrap();
                    traffic.lock().pack_bytes += req.body().len() - offset;
                }
                (rpc(&repo, service, req.body()), "result")
            };
            Response::builder()
                .header(
                    header::CONTENT_TYPE,
                    format!("application/x-git-{service}-{kind}"),
                )
                .body(body.into())
                .unwrap()
        };
        std::future::ready(response)
    });
    (
        Listener::start(runtime, move |stream| http1::serve(stream, handler.clone())),
        remote,
    )
}
