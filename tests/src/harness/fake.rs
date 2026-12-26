//! A loopback HTTP server that stands in for tuners, metadata providers and other remote hosts.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use super::{Headers, Json, parse_query, unquote_plus};

#[derive(Clone, Debug)]
pub struct Request {
    pub method: String,
    /// The request target as sent, with its query.
    pub target: String,
    pub headers: Headers,
    pub body: Vec<u8>,
}

impl Request {
    pub fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or("")
    }

    /// The decoded query as one string.
    pub fn query(&self) -> String {
        unquote_plus(self.target.split_once('?').map_or("", |(_, query)| query))
    }

    /// The decoded query parameters, sorted.
    pub fn params(&self) -> Vec<(String, String)> {
        let mut pairs = parse_query(self.target.split_once('?').map_or("", |(_, query)| query));
        pairs.sort();
        pairs
    }

    pub fn param(&self, name: &str) -> Option<String> {
        let query = self.target.split_once('?')?.1;
        parse_query(query).into_iter().find(|(key, _)| key == name).map(|(_, value)| value)
    }
}

type Stream = Box<dyn FnOnce(&mut dyn Write) -> io::Result<()> + Send>;

pub struct Reply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    body: Vec<u8>,
    stream: Option<Stream>,
}

impl Reply {
    pub fn new(status: u16, media_type: &str, body: impl Into<Vec<u8>>) -> Reply {
        let headers = if media_type.is_empty() { vec![] } else { vec![("Content-Type".into(), media_type.into())] };
        Reply { status, headers, body: body.into(), stream: None }
    }

    pub fn json(body: impl Into<Json>) -> Reply {
        Reply::new(200, "application/json", body.into().to_string())
    }

    pub fn status(status: u16) -> Reply {
        Reply::new(status, "", "")
    }

    /// A body without a length. The connection closes when `write` returns.
    pub fn stream(media_type: &str, write: impl FnOnce(&mut dyn Write) -> io::Result<()> + Send + 'static) -> Reply {
        Reply { stream: Some(Box::new(write)), ..Reply::new(200, media_type, "") }
    }

    pub fn header(mut self, name: &str, value: impl Into<String>) -> Reply {
        self.headers.push((name.into(), value.into()));
        self
    }
}

/// Answers requests until it is dropped. Each connection has its own thread.
pub struct Fake {
    pub port: u16,
    log: Arc<Mutex<Vec<Request>>>,
    open: Arc<Mutex<Vec<TcpStream>>>,
    stopping: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Fake {
    pub fn serve(answer: impl Fn(&Request) -> Reply + Send + Sync + 'static) -> Fake {
        Fake::serve_on(TcpListener::bind("127.0.0.1:0").expect("a loopback port"), answer)
    }

    pub fn serve_on(listener: TcpListener, answer: impl Fn(&Request) -> Reply + Send + Sync + 'static) -> Fake {
        let port = listener.local_addr().unwrap().port();
        let (log, open, stopping) = (
            Arc::<Mutex<Vec<Request>>>::default(),
            Arc::<Mutex<Vec<TcpStream>>>::default(),
            Arc::<AtomicBool>::default(),
        );
        let answer = Arc::new(answer);
        let shared = (log.clone(), open.clone(), stopping.clone());
        let worker = std::thread::spawn(move || {
            let (log, open, stopping) = shared;
            for stream in listener.incoming().flatten() {
                if stopping.load(Ordering::SeqCst) {
                    break;
                }
                open.lock().unwrap().extend(stream.try_clone());
                let (answer, log) = (answer.clone(), log.clone());
                std::thread::spawn(move || {
                    let _ = converse(&stream, &|request| {
                        log.lock().unwrap().push(request.clone());
                        answer(request)
                    });
                    let _ = stream.shutdown(Shutdown::Both);
                });
            }
        });
        Fake { port, log, open, stopping, worker: Some(worker) }
    }

    pub fn address(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    /// Every request so far.
    pub fn log(&self) -> Vec<Request> {
        self.log.lock().unwrap().clone()
    }

    pub fn clear(&self) {
        self.log.lock().unwrap().clear();
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        for stream in self.open.lock().unwrap().iter() {
            let _ = stream.shutdown(Shutdown::Both);
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Serves one connection until either side closes it. TLS tests pass their own stream.
pub fn converse<S>(stream: S, answer: &dyn Fn(&Request) -> Reply) -> io::Result<()>
where
    S: Read + Write,
{
    let mut stream = BufReader::new(stream);
    loop {
        let mut lines = Vec::new();
        loop {
            let mut line = String::new();
            if stream.read_line(&mut line)? == 0 {
                return Ok(());
            }
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            lines.push(line.to_string());
        }
        let Some((first, rest)) = lines.split_first() else {
            continue;
        };
        let mut words = first.split(' ');
        let (method, target) = (words.next().unwrap_or("").to_string(), words.next().unwrap_or("").to_string());
        let split =
            |line: &String| line.split_once(':').map(|(name, value)| (name.to_string(), value.trim().to_string()));
        let headers = Headers(rest.iter().filter_map(split).collect());
        let mut body = vec![0; headers.get("content-length").and_then(|size| size.parse().ok()).unwrap_or(0)];
        stream.read_exact(&mut body)?;
        let close = headers.get("connection").is_some_and(|value| value.eq_ignore_ascii_case("close"));
        let request = Request { method, target, headers, body };
        let reply = answer(&request);
        let mut head = format!("HTTP/1.1 {} Fake\r\n", reply.status);
        for (name, value) in &reply.headers {
            head += &format!("{name}: {value}\r\n");
        }
        let given = |name: &str| reply.headers.iter().any(|(key, _)| key.eq_ignore_ascii_case(name));
        if reply.stream.is_some() {
            head += "Connection: close\r\n";
        } else if !given("content-length") {
            head += &format!("Content-Length: {}\r\n", reply.body.len());
        }
        let out = stream.get_mut();
        out.write_all((head + "\r\n").as_bytes())?;
        if let Some(write) = reply.stream {
            write(out)?;
            return out.flush();
        }
        if request.method != "HEAD" {
            out.write_all(&reply.body)?;
        }
        out.flush()?;
        if close {
            return Ok(());
        }
    }
}
