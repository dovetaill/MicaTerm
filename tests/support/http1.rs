use std::sync::Arc;

use bytes::Bytes;
use http::{Request, Response, header};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};

/// Close the wire after consuming a request to exercise unknown write outcomes.
#[derive(Clone)]
pub struct DropResponse;

// One HTTP/1 exchange per connection, with real wire headers and content lengths.
pub async fn serve<S, F, Fut>(stream: S, handler: Arc<F>)
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: Fn(Request<Bytes>) -> Fut,
    Fut: Future<Output = Response<Bytes>>,
{
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    if stream.read_line(&mut line).await.unwrap() == 0 {
        return;
    }
    let mut parts = line.split_ascii_whitespace();
    let mut request = Request::builder()
        .method(parts.next().unwrap())
        .uri(parts.next().unwrap());
    loop {
        line.clear();
        stream.read_line(&mut line).await.unwrap();
        if line == "\r\n" {
            break;
        }
        let (name, value) = line.trim_end().split_once(':').unwrap();
        request = request.header(name, value.trim_start());
    }
    let size = request
        .headers_ref()
        .unwrap()
        .get(header::CONTENT_LENGTH)
        .map_or(0, |v| v.to_str().unwrap().parse().unwrap());
    let mut body = vec![0; size];
    stream.read_exact(&mut body).await.unwrap();
    let reply = handler(request.body(body.into()).unwrap()).await;
    if reply.extensions().get::<DropResponse>().is_some() {
        return;
    }
    let mut head = format!(
        "HTTP/1.1 {}\r\ncontent-length: {}\r\nconnection: close\r\n",
        reply.status(),
        reply.body().len()
    );
    for (name, value) in reply.headers() {
        head.push_str(&format!("{name}: {}\r\n", value.to_str().unwrap()));
    }
    head.push_str("\r\n");
    let stream = stream.get_mut();
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(reply.body()).await.unwrap();
    stream.shutdown().await.unwrap();
}

pub fn reply(status: u16, body: impl Into<Bytes>) -> Response<Bytes> {
    Response::builder()
        .status(status)
        .body(body.into())
        .unwrap()
}
