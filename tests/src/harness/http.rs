//! A small blocking HTTP/1.1 client. It sends exactly the path and headers a test gives it,
//! including malformed ones that a full client library would refuse or normalize.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use super::Json;

/// Response headers. Lookups ignore case.
#[derive(Clone, Debug, Default)]
pub struct Headers(pub Vec<(String, String)>);

impl Headers {
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.iter().find(|(key, _)| key.eq_ignore_ascii_case(name)).map(|(_, value)| value.as_str())
    }

    pub fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> {
        self.0.iter().filter(move |(key, _)| key.eq_ignore_ascii_case(name)).map(|(_, value)| value.as_str())
    }

    /// The lowercase media type without parameters, or "".
    pub fn media_type(&self) -> String {
        self.get("content-type").unwrap_or("").split(';').next().unwrap_or("").trim().to_ascii_lowercase()
    }
}

#[derive(Clone, Debug, Default)]
pub struct Response {
    pub status: u16,
    pub headers: Headers,
    pub body: Vec<u8>,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name)
    }

    /// The body of an answer that the server declares as JSON.
    #[track_caller]
    pub fn json(&self) -> Json {
        assert_eq!(self.headers.media_type(), "application/json", "{}", self.preview());
        Json::parse(&self.body).unwrap_or_else(|error| panic!("{error}: {}", self.preview()))
    }

    #[track_caller]
    pub fn text(&self) -> &str {
        std::str::from_utf8(&self.body).expect("the body is UTF-8")
    }

    pub fn preview(&self) -> String {
        String::from_utf8_lossy(&self.body[..self.body.len().min(200)]).into_owned()
    }
}

/// One TCP connection. It stays open between requests when the server allows it.
pub struct Connection {
    address: String,
    stream: BufReader<TcpStream>,
    reusable: bool,
}

fn bad(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

impl Connection {
    pub fn open(address: &str, timeout: Duration) -> io::Result<Connection> {
        let target = address.to_socket_addrs()?.next().ok_or_else(|| bad("no address"))?;
        Connection::over(TcpStream::connect_timeout(&target, timeout)?, address, timeout)
    }

    /// Like [`Connection::open`], on a stream that the test connected itself.
    pub fn over(stream: TcpStream, address: &str, timeout: Duration) -> io::Result<Connection> {
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        stream.set_nodelay(true)?;
        Ok(Connection { address: address.into(), stream: BufReader::new(stream), reusable: true })
    }

    /// The raw socket, for tests that write their own bytes or time out reads.
    pub fn socket(&self) -> &TcpStream {
        self.stream.get_ref()
    }

    /// Whether another request can use this connection.
    pub fn reusable(&self) -> bool {
        self.reusable
    }

    pub fn send(&mut self, method: &str, path: &str, headers: &[(&str, &str)], body: Option<&[u8]>) -> io::Result<()> {
        let given = |name: &str| headers.iter().any(|(key, _)| key.eq_ignore_ascii_case(name));
        let mut head = format!("{method} {path} HTTP/1.1\r\n");
        if !given("host") {
            head += &format!("Host: {}\r\n", self.address);
        }
        if !given("accept-encoding") {
            head += "Accept-Encoding: identity\r\n";
        }
        if !given("content-length") && !given("transfer-encoding") {
            match body {
                Some(body) => head += &format!("Content-Length: {}\r\n", body.len()),
                None if matches!(method, "POST" | "PUT" | "PATCH") => head += "Content-Length: 0\r\n",
                None => {}
            }
        }
        for (name, value) in headers {
            head += &format!("{name}: {value}\r\n");
        }
        head += "\r\n";
        let mut bytes = head.into_bytes();
        bytes.extend_from_slice(body.unwrap_or_default());
        self.stream.get_mut().write_all(&bytes)
    }

    fn line(&mut self) -> io::Result<String> {
        let mut line = Vec::new();
        self.stream.read_until(b'\n', &mut line)?;
        if line.pop() != Some(b'\n') {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the server closed the connection"));
        }
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        Ok(line.iter().map(|byte| *byte as char).collect())
    }

    /// Reads the status line and headers. The returned body reads until the response ends.
    pub fn receive(&mut self, method: &str) -> io::Result<(u16, Headers, Body<'_>)> {
        let (status, headers) = loop {
            let line = self.line()?;
            let status = line.strip_prefix("HTTP/1.").and_then(|rest| rest.get(2..5));
            let status: u16 =
                status.and_then(|code| code.parse().ok()).ok_or_else(|| bad(format!("bad status line {line:?}")))?;
            let mut headers = Vec::new();
            loop {
                let line = self.line()?;
                if line.is_empty() {
                    break;
                }
                let (name, value) = line.split_once(':').ok_or_else(|| bad(format!("bad header {line:?}")))?;
                headers.push((name.to_string(), value.trim().to_string()));
            }
            if status != 100 {
                break (status, Headers(headers));
            }
        };
        let chunked = headers.get("transfer-encoding").is_some_and(|value| value.eq_ignore_ascii_case("chunked"));
        let length = headers.get("content-length").and_then(|value| value.parse().ok());
        let left = if method == "HEAD" || matches!(status, 204 | 304) || status < 200 {
            Left::Bytes(0)
        } else if chunked {
            Left::Chunk { first: true, bytes: 0 }
        } else {
            length.map_or(Left::Eof, Left::Bytes)
        };
        let close = headers.get("connection").is_some_and(|value| value.eq_ignore_ascii_case("close"));
        self.reusable = !close && !matches!(left, Left::Eof);
        Ok((status, headers, Body { connection: self, left }))
    }

    pub fn request(
        &mut self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> io::Result<Response> {
        self.reusable = false; // Until the whole response has arrived.
        self.send(method, path, headers, body)?;
        let (status, headers, mut reader) = self.receive(method)?;
        let mut body = Vec::new();
        reader.read_to_end(&mut body)?;
        Ok(Response { status, headers, body })
    }
}

enum Left {
    Bytes(u64),
    Chunk { first: bool, bytes: u64 },
    Eof,
}

/// A response body. It implements [`Read`], so tests can stop early or measure progress.
pub struct Body<'a> {
    connection: &'a mut Connection,
    left: Left,
}

impl Read for Body<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if let Left::Chunk { first, bytes: 0 } = self.left {
            if !first {
                self.connection.line()?;
            }
            let line = self.connection.line()?;
            let size = u64::from_str_radix(line.split(';').next().unwrap_or("").trim(), 16);
            let bytes = size.map_err(|_| bad(format!("bad chunk size {line:?}")))?;
            self.left = Left::Chunk { first: false, bytes };
            if bytes == 0 {
                while !self.connection.line()?.is_empty() {}
                self.left = Left::Bytes(0);
            }
        }
        let limit = match self.left {
            Left::Bytes(bytes) | Left::Chunk { bytes, .. } => buffer.len().min(bytes.try_into().unwrap_or(usize::MAX)),
            Left::Eof => buffer.len(),
        };
        if limit == 0 {
            return Ok(0);
        }
        let count = self.connection.stream.read(&mut buffer[..limit])?;
        match &mut self.left {
            Left::Eof => {}
            _ if count == 0 => {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the body is short"));
            }
            Left::Bytes(bytes) | Left::Chunk { bytes, .. } => *bytes -= count as u64,
        }
        Ok(count)
    }
}

/// One request on its own connection.
pub fn fetch(
    address: &str,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    timeout: Duration,
) -> io::Result<Response> {
    Connection::open(address, timeout)?.request(method, path, headers, body)
}
