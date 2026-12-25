//! A minimal RFC 6455 client: masked text frames out, unfragmented frames in.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use rand::Rng;
use sha1::Digest;

use super::http::Connection;
use super::{Headers, Json, secs};

const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

pub struct Socket {
    pub status: u16,
    stream: TcpStream,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Message(Json),
    Closed(Option<u16>),
}

impl Socket {
    /// Sends the handshake. Check `status` before using the socket: 101 means it is open.
    #[track_caller]
    pub fn open(address: &str, path: &str, headers: &[(&str, &str)]) -> Socket {
        let connection = Connection::open(address, secs(10)).expect("the server accepts connections");
        Socket::over(connection, path, headers)
    }

    /// Like [`Socket::open`], on an open connection.
    #[track_caller]
    pub fn over(mut connection: Connection, path: &str, headers: &[(&str, &str)]) -> Socket {
        let key = base64::engine::general_purpose::STANDARD.encode(rand::thread_rng().r#gen::<[u8; 16]>());
        let mut all = vec![
            ("Upgrade", "websocket"),
            ("Connection", "Upgrade"),
            ("Sec-WebSocket-Key", &key),
            ("Sec-WebSocket-Version", "13"),
        ];
        all.extend_from_slice(headers);
        connection.send("GET", path, &all, None).expect("the handshake is sent");
        // The server speaks after the handshake, and frames must not end up in the HTTP buffer.
        let stream = connection.socket().try_clone().expect("the socket can be shared");
        let (status, headers) = handshake(&stream);
        if status == 101 {
            let digest = sha1::Sha1::digest(format!("{key}{GUID}"));
            let accept = base64::engine::general_purpose::STANDARD.encode(digest);
            assert_eq!(headers.get("sec-websocket-accept"), Some(accept.as_str()));
        }
        Socket { status, stream }
    }

    /// Opens `/socket` with a token and reads the greeting.
    #[track_caller]
    pub fn connect(address: &str, token: &str, headers: &[(&str, &str)]) -> Socket {
        let mut socket = Socket::open(address, &format!("/socket?api_key={token}&deviceId=x"), headers);
        assert_eq!(socket.status, 101);
        let hello = socket.message();
        assert!(hello["MessageType"] == "ForceKeepAlive" && hello["Data"] == 60, "{hello}");
        socket
    }

    pub fn stream(&self) -> &TcpStream {
        &self.stream
    }

    pub fn set_timeout(&self, timeout: Duration) {
        self.stream.set_read_timeout(Some(timeout)).unwrap();
    }

    pub fn frame(&mut self) -> io::Result<(u8, Vec<u8>)> {
        let mut head = [0; 2];
        self.stream.read_exact(&mut head)?;
        let size = match head[1] & 0x7f {
            126 => {
                let mut size = [0; 2];
                self.stream.read_exact(&mut size)?;
                u16::from_be_bytes(size) as usize
            }
            127 => {
                let mut size = [0; 8];
                self.stream.read_exact(&mut size)?;
                u64::from_be_bytes(size) as usize
            }
            size => size as usize,
        };
        assert!(head[0] & 0x80 != 0, "fragmented frames are not expected");
        let mut payload = vec![0; size];
        self.stream.read_exact(&mut payload)?;
        Ok((head[0] & 0x0f, payload))
    }

    pub fn write(&mut self, opcode: u8, payload: &[u8]) -> io::Result<()> {
        let mask: [u8; 4] = rand::random();
        let mut frame = vec![0x80 | opcode];
        match payload.len() {
            size @ 0..126 => frame.push(0x80 | size as u8),
            size @ 126..65536 => {
                frame.push(0x80 | 126);
                frame.extend((size as u16).to_be_bytes());
            }
            size => {
                frame.push(0x80 | 127);
                frame.extend((size as u64).to_be_bytes());
            }
        }
        frame.extend(mask);
        frame.extend(payload.iter().enumerate().map(|(index, byte)| byte ^ mask[index % 4]));
        self.stream.write_all(&frame)
    }

    #[track_caller]
    pub fn send(&mut self, message: impl Into<Json>) {
        self.write(1, message.into().to_string().as_bytes()).expect("the message is sent");
    }

    /// The next text message or close frame. Answers pings.
    pub fn event(&mut self) -> io::Result<Event> {
        loop {
            match self.frame()? {
                (1, payload) => {
                    return Ok(Event::Message(Json::parse(&payload).map_err(io::Error::other)?));
                }
                (8, payload) => {
                    return Ok(Event::Closed(payload.first_chunk().map(|code| u16::from_be_bytes(*code))));
                }
                (9, payload) => self.write(10, &payload)?,
                _ => {}
            }
        }
    }

    /// Like [`Socket::event`], but skips `UserDataChanged`, which playback reports cause at any time.
    #[track_caller]
    pub fn receive(&mut self) -> Event {
        loop {
            match self.event().expect("a message arrives") {
                Event::Message(message)
                    if message.get("MessageType").is_some_and(|kind| *kind == "UserDataChanged") => {}
                event => return event,
            }
        }
    }

    /// The next message, skipping `UserDataChanged`. Fails the test if the server closes.
    #[track_caller]
    pub fn message(&mut self) -> Json {
        match self.receive() {
            Event::Message(message) => message,
            Event::Closed(code) => panic!("the server closed the socket with {code:?}"),
        }
    }

    /// Reads until the server ends the connection. Returns the close code, if it sent one.
    #[track_caller]
    pub fn closed(&mut self) -> Option<u16> {
        loop {
            match self.event() {
                Ok(Event::Closed(code)) => return code,
                Ok(Event::Message(_)) => {}
                Err(error) if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                    panic!("the server kept the socket open")
                }
                Err(_) => return None,
            }
        }
    }

    pub fn close(mut self) {
        let _ = self.write(8, &1000u16.to_be_bytes());
    }
}

/// Reads the response head one byte at a time, so no frame is consumed.
#[track_caller]
fn handshake(mut stream: &TcpStream) -> (u16, Headers) {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        assert!(stream.read(&mut byte).expect("the handshake is answered") == 1, "closed during the handshake");
        head.push(byte[0]);
    }
    let head = String::from_utf8(head).expect("headers are ASCII");
    let mut lines = head.lines();
    let status = lines.next().and_then(|line| line.split(' ').nth(1)).and_then(|code| code.parse().ok());
    let split = |line: &str| line.split_once(": ").map(|(name, value)| (name.to_string(), value.to_string()));
    (status.expect("a status line"), Headers(lines.filter_map(split).collect()))
}

/// The messages so far, and whether the socket has closed.
type Received = (Vec<(Instant, Json)>, bool);

/// Collects messages in the background with their arrival times.
pub struct Listener {
    pub status: u16,
    writer: Socket,
    state: Arc<Mutex<Received>>,
}

impl Listener {
    #[track_caller]
    pub fn open(address: &str, path: &str, headers: &[(&str, &str)]) -> Listener {
        let writer = Socket::open(address, path, headers);
        let state = Arc::new(Mutex::<Received>::new((Vec::new(), writer.status != 101)));
        if writer.status == 101 {
            writer.stream.set_read_timeout(None).unwrap();
            let stream = writer.stream.try_clone().unwrap();
            let mut reader = Socket { status: 101, stream };
            let state = state.clone();
            std::thread::spawn(move || {
                while let Ok(Event::Message(message)) = reader.event() {
                    state.lock().unwrap().0.push((Instant::now(), message));
                }
                state.lock().unwrap().1 = true;
            });
        }
        Listener { status: writer.status, writer, state }
    }

    pub fn timed_messages(&self) -> Vec<(Instant, Json)> {
        self.state.lock().unwrap().0.clone()
    }

    pub fn messages(&self) -> Vec<Json> {
        self.timed_messages().into_iter().map(|(_, message)| message).collect()
    }

    /// Messages of one type.
    pub fn of_type(&self, kind: &str) -> Vec<Json> {
        self.messages().into_iter().filter(|message| message["MessageType"] == kind).collect()
    }

    pub fn is_closed(&self) -> bool {
        self.state.lock().unwrap().1
    }

    #[track_caller]
    pub fn send(&mut self, message: impl Into<Json>) {
        self.writer.send(message);
    }

    pub fn close(self) {}
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = self.writer.write(8, &1000u16.to_be_bytes());
        let _ = self.writer.stream.shutdown(std::net::Shutdown::Both);
    }
}
