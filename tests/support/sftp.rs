use super::{
    sftp::SftpService,
    ssh::{KnownHostsStore, client::SshClientHandler},
};
use russh::{client, keys, server};
use std::{path::Path, sync::Arc};

/// Bind a normal panel to an authenticated, in-memory SSH transport.
pub async fn binding(known_hosts: &Path) -> SftpService {
    struct Peer;
    impl server::Handler for Peer {
        type Error = anyhow::Error;
        async fn auth_none(&mut self, _: &str) -> anyhow::Result<server::Auth> {
            Ok(server::Auth::Accept)
        }
    }
    let key =
        keys::PrivateKey::random(&mut keys::key::safe_rng(), keys::Algorithm::Ed25519).unwrap();
    let known_hosts = KnownHostsStore::new(known_hosts);
    known_hosts
        .trust_openssh_key("fixture", 22, &key.public_key().to_openssh().unwrap())
        .unwrap();
    let (local, remote) = tokio::io::duplex(65536);
    tokio::spawn(async move {
        let config = server::Config {
            keys: vec![key],
            ..Default::default()
        };
        server::run_stream(Arc::new(config), remote, Peer)
            .await
            .unwrap()
            .await
            .unwrap();
    });
    let handler = SshClientHandler::new(
        "fixture".into(),
        22,
        known_hosts,
        tokio::sync::mpsc::unbounded_channel().0,
    );
    let mut handle = client::connect_stream(Arc::default(), local, handler)
        .await
        .unwrap();
    assert!(handle.authenticate_none("fixture").await.unwrap().success());
    SftpService::from_ssh_handle(Arc::new(handle), "/files".into())
}
