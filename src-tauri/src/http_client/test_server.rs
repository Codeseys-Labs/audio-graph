//! Local HTTP/1.1 fixture. The peer port identifies the accepted TCP socket.
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

#[derive(Clone)]
pub(crate) struct Request {
    pub peer: SocketAddr,
    pub target: String,
    pub authorization: Option<String>,
    pub proxy_authorization: Option<String>,
    pub body: Vec<u8>,
}

pub(crate) struct Server {
    pub url: String,
    requests: Arc<Mutex<Vec<Request>>>,
    listener: tokio::task::JoinHandle<()>,
}

impl Server {
    pub async fn start(reply: impl Fn(&Request) -> String + Send + Sync + 'static) -> Self {
        let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", socket.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = requests.clone();
        let reply = Arc::new(reply);
        let listener = tokio::spawn(async move {
            loop {
                let (stream, peer) = socket.accept().await.unwrap();
                let log = log.clone();
                let reply = reply.clone();
                tokio::spawn(async move {
                    let mut stream = BufReader::new(stream);
                    let mut line = String::new();
                    loop {
                        line.clear();
                        if stream.read_line(&mut line).await.unwrap_or(0) == 0 {
                            break;
                        }
                        let target = line.split_whitespace().nth(1).unwrap().to_owned();
                        let mut authorization = None;
                        let mut proxy_authorization = None;
                        let mut len = 0;
                        loop {
                            line.clear();
                            stream.read_line(&mut line).await.unwrap();
                            if line == "\r\n" {
                                break;
                            }
                            let (name, value) = line.split_once(':').unwrap();
                            if name.eq_ignore_ascii_case("Content-Length") {
                                len = value.trim().parse().unwrap();
                            } else if name.eq_ignore_ascii_case("Authorization") {
                                authorization = Some(value.trim().to_owned());
                            } else if name.eq_ignore_ascii_case("Proxy-Authorization") {
                                proxy_authorization = Some(value.trim().to_owned());
                            }
                        }
                        let mut body = vec![0; len];
                        stream.read_exact(&mut body).await.unwrap();
                        let request = Request {
                            peer,
                            target,
                            authorization,
                            proxy_authorization,
                            body,
                        };
                        let bytes = reply(&request);
                        log.lock().unwrap().push(request);
                        if stream.get_mut().write_all(bytes.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        Self {
            url,
            requests,
            listener,
        }
    }

    pub fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.listener.abort();
    }
}

pub(crate) fn ok(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}
