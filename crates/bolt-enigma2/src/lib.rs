//! Client for Enigma2 receivers running OpenWebif.

mod discover;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};

pub use discover::{Found, discover};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// Tuning can take several seconds when the dish has to switch satellite.
const STREAM_TIMEOUT: Duration = Duration::from_secs(12);
pub const STREAM_PORT: u16 = 8001;
/// How long a tuner takes to become free after a stream or the TV lets go.
const RELEASE_DELAY: Duration = Duration::from_millis(700);
const RELEASE_ATTEMPTS: u32 = 5;
/// How long a receiver may take to say that it is there.
const PRESENCE_TIMEOUT: Duration = Duration::from_secs(3);
/// How long to leave a receiver alone that has just started.
const SETTLE_TIME: Duration = Duration::from_secs(15);
const MAX_RESPONSE: u64 = 64 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{}", http_problem(.0))]
    Http(ureq::Error),
    #[error("the receiver wants a user name and password")]
    Password {
        /// Whether it is certain that OpenWebif is asking.
        openwebif: bool,
    },
    #[error("no Enigma2 receiver with OpenWebif at this address")]
    NotReceiver,
    #[error("the receiver does not offer streams on port {0}")]
    NoStreams(u16),
    #[error("{}", io_problem(.0))]
    Io(#[from] std::io::Error),
    #[error("the receiver refused the stream: {0}")]
    Refused(String),
    #[error("the receiver sent no picture. The channel may be off air, or the tuner may be busy")]
    NoData,
    #[error("the receiver's tuner is in use for a channel on another frequency")]
    Busy,
    #[error("the receiver is recording, so its tuner cannot be freed")]
    Recording,
    #[error("the receiver's tuner is in use by another device")]
    BusyElsewhere,
    #[error("the receiver has just started. The channel will follow in a moment")]
    Starting,
}

impl From<ureq::Error> for Error {
    fn from(error: ureq::Error) -> Self {
        match error {
            // What something else at this address might answer.
            ureq::Error::StatusCode(404) | ureq::Error::Json(_) => Self::NotReceiver,
            error => Self::Http(error),
        }
    }
}

const NO_ANSWER: &str = "the receiver is not answering. It may be off or restarting";

/// Says in plain words what went wrong. Only rare problems keep their
/// technical description, which then helps to find the cause.
fn http_problem(error: &ureq::Error) -> String {
    match error {
        ureq::Error::Io(e) => io_problem(e),
        ureq::Error::Timeout(_) | ureq::Error::ConnectionFailed => NO_ANSWER.into(),
        ureq::Error::HostNotFound => "there is no device with this name on the network".into(),
        ureq::Error::StatusCode(code) => format!("the receiver reported a problem (code {code})"),
        e => format!("could not reach the receiver: {e}"),
    }
}

fn io_problem(error: &std::io::Error) -> String {
    use std::io::ErrorKind as Kind;
    match error.kind() {
        Kind::ConnectionRefused | Kind::TimedOut | Kind::WouldBlock => NO_ANSWER.into(),
        Kind::HostUnreachable | Kind::NetworkUnreachable | Kind::NetworkDown => {
            "the receiver cannot be found on the network. It may be off".into()
        }
        Kind::ConnectionReset
        | Kind::ConnectionAborted
        | Kind::BrokenPipe
        | Kind::UnexpectedEof => "the connection to the receiver was lost".into(),
        _ => format!("could not reach the receiver: {error}"),
    }
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bouquet {
    pub reference: String,
    pub name: String,
    pub channels: Vec<Channel>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Channel {
    #[serde(rename = "servicereference")]
    pub reference: String,
    #[serde(rename = "servicename", default, deserialize_with = "text")]
    pub name: String,
}

impl Channel {
    /// False for list headings and for entries that point at internet streams.
    fn is_broadcast(&self) -> bool {
        let mut fields = self.reference.split(':');
        fields.next() == Some("1")
            && fields.next() == Some("0")
            && !self.reference.contains("%3a//")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Event {
    /// Service reference of the channel.
    #[serde(rename = "sref")]
    pub channel: String,
    #[serde(default, deserialize_with = "text")]
    pub title: String,
    /// Unix time in seconds.
    #[serde(rename = "begin_timestamp", default, deserialize_with = "number")]
    pub start: i64,
    /// Seconds.
    #[serde(rename = "duration_sec", default, deserialize_with = "number")]
    pub duration: i64,
    #[serde(rename = "shortdesc", default, deserialize_with = "text")]
    pub summary: String,
    #[serde(rename = "longdesc", default, deserialize_with = "text")]
    pub description: String,
}

impl Event {
    pub fn end(&self) -> i64 {
        self.start + self.duration
    }
}

/// Channels without guide data have nulls where others have text.
fn text<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<String, D::Error> {
    let raw = Option::<String>::deserialize(d)?.unwrap_or_default();
    // DVB uses U+008A as its line break.
    Ok(unescape(&raw.replace('\u{8a}', "\n")).trim().to_owned())
}

/// Undoes the escapes OpenWebif puts in some text for HTML, each only once.
/// Anything else with an ampersand stays as it is.
fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let escape = rest.find(';').and_then(|end| {
            let character = escaped(&rest[1..end])?;
            Some((character, end + 1))
        });
        let (character, length) = escape.unwrap_or(('&', 1));
        out.push(character);
        rest = &rest[length..];
    }
    out + rest
}

/// The character that an escape stands for, given what is between `&` and `;`.
fn escaped(name: &str) -> Option<char> {
    match name {
        "amp" => Some('&'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "nbsp" => Some(' '),
        _ => {
            let number = name.strip_prefix('#')?;
            let code = match number.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16),
                None => number.parse(),
            };
            char::from_u32(code.ok()?).filter(|c| *c == '\n' || !c.is_control())
        }
    }
}

fn number<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<i64, D::Error> {
    Ok(Option::<i64>::deserialize(d)?.unwrap_or_default())
}

/// OpenWebif sends some flags as text.
fn flag<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<bool, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Flag {
        Bool(bool),
        Text(String),
    }
    Ok(match Flag::deserialize(d)? {
        Flag::Bool(b) => b,
        Flag::Text(t) => t.eq_ignore_ascii_case("true"),
    })
}

fn agent(limit: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_global(Some(limit))
        // Keeps the headers of refusals, which say who refused.
        .http_status_as_error(false)
        .build()
        .into()
}

#[derive(Clone)]
pub struct Client {
    host: String,
    web_port: u16,
    stream_port: u16,
    /// Value of the header that logs in, if there is a password.
    login: Option<String>,
    agent: ureq::Agent,
    /// The same for all clones.
    presence: Arc<Mutex<Presence>>,
}

/// What is known about the receiver being there.
#[derive(Clone, Copy)]
enum Presence {
    Here,
    Away,
    /// It was away until this moment.
    Back(Instant),
}

impl Client {
    /// `address` is a host name or IP, with an optional web interface port.
    pub fn new(address: &str) -> Self {
        let address = address.trim();
        let address = address.strip_prefix("http://").unwrap_or(address);
        let address = address.trim_end_matches('/');
        let (host, web_port) = match address.rsplit_once(':') {
            Some((host, port)) => match port.parse() {
                Ok(port) => (host, port),
                Err(_) => (address, 80),
            },
            None => (address, 80),
        };
        Self {
            host: host.to_owned(),
            web_port,
            stream_port: STREAM_PORT,
            login: None,
            agent: agent(REQUEST_TIMEOUT),
            presence: Arc::new(Mutex::new(Presence::Here)),
        }
    }

    pub fn with_stream_port(mut self, port: u16) -> Self {
        self.stream_port = port;
        self
    }

    /// Logs in with every request, unless both are empty.
    pub fn with_login(mut self, user: &str, password: &str) -> Self {
        self.login = (!user.is_empty() || !password.is_empty()).then(|| {
            let login = BASE64_STANDARD.encode(format!("{user}:{password}"));
            format!("Basic {login}")
        });
        self
    }

    /// Gives up on requests that take longer.
    fn with_limit(mut self, limit: Duration) -> Self {
        self.agent = agent(limit);
        self
    }

    /// The receiver's brand and model.
    pub fn device(&self) -> Result<String> {
        #[derive(Deserialize)]
        struct Response {
            info: Info,
        }
        #[derive(Deserialize)]
        struct Info {
            #[serde(default, deserialize_with = "text")]
            brand: String,
            #[serde(default, deserialize_with = "text")]
            model: String,
        }
        let Response { info } = self.get("about", &[])?;
        let name = format!("{} {}", info.brand, info.model);
        Ok(match name.trim() {
            "" => "Enigma2 receiver".to_owned(),
            name => name.to_owned(),
        })
    }

    /// Finds out whether streams can be had, without tuning to anything.
    pub fn check_streams(&self) -> Result<()> {
        match self.stream_socket() {
            Ok(_) => Ok(()),
            Err(_) => Err(Error::NoStreams(self.stream_port)),
        }
    }

    fn stream_socket(&self) -> Result<TcpStream> {
        let address = (self.host.as_str(), self.stream_port)
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| std::io::Error::other("the receiver's name has no address"))?;
        Ok(TcpStream::connect_timeout(&address, CONNECT_TIMEOUT)?)
    }

    fn get<T: DeserializeOwned>(&self, method: &str, query: &[(&str, &str)]) -> Result<T> {
        let url = format!("http://{}:{}/api/{method}", self.host, self.web_port);
        let mut request = self.agent.get(url).query_pairs(query.iter().copied());
        if let Some(login) = &self.login {
            request = request.header("Authorization", login);
        }
        let mut response = request.call()?;
        let status = response.status().as_u16();
        if status == 401 {
            let realm = response.headers().get("WWW-Authenticate");
            let realm = realm.and_then(|r| r.to_str().ok()).unwrap_or_default();
            return Err(Error::Password {
                openwebif: realm.to_lowercase().contains("openwebif"),
            });
        }
        if status >= 400 {
            return Err(ureq::Error::StatusCode(status).into());
        }
        Ok(response
            .body_mut()
            .with_config()
            .limit(MAX_RESPONSE)
            .read_json()?)
    }

    /// Every TV bouquet with its channels, in receiver order.
    pub fn bouquets(&self) -> Result<Vec<Bouquet>> {
        #[derive(Deserialize)]
        struct Response {
            services: Vec<Entry>,
        }
        #[derive(Deserialize)]
        struct Entry {
            #[serde(flatten)]
            info: Channel,
            #[serde(default)]
            subservices: Vec<Channel>,
        }
        let response: Response = self.get("getallservices", &[])?;
        Ok(response
            .services
            .into_iter()
            .map(|entry| Bouquet {
                reference: entry.info.reference,
                name: entry.info.name,
                channels: entry
                    .subservices
                    .into_iter()
                    .filter(Channel::is_broadcast)
                    .collect(),
            })
            .filter(|b| !b.channels.is_empty())
            .collect())
    }

    /// The current and following programme of every channel in a bouquet.
    pub fn now_next(&self, bouquet: &str) -> Result<Vec<Event>> {
        self.events("epgnownext", &[("bRef", bouquet)])
    }

    /// Programmes of every channel in a bouquet that are on at some time from
    /// `start`, in Unix time, until `length` seconds later.
    pub fn bouquet_guide(&self, bouquet: &str, start: i64, length: i64) -> Result<Vec<Event>> {
        // The end is a number of minutes, despite its name.
        let (start, minutes) = (start.to_string(), (length / 60).to_string());
        self.events(
            "epgmulti",
            &[("bRef", bouquet), ("time", &start), ("endTime", &minutes)],
        )
    }

    /// All known programmes of one channel, from the current one on.
    pub fn guide(&self, channel: &str) -> Result<Vec<Event>> {
        self.events("epgservice", &[("sRef", channel)])
    }

    fn events(&self, method: &str, query: &[(&str, &str)]) -> Result<Vec<Event>> {
        #[derive(Deserialize)]
        struct Response {
            #[serde(default)]
            events: Vec<Event>,
        }
        let response: Response = self.get(method, query)?;
        let mut events = response.events;
        events.retain(|e| e.start > 0 && !e.title.is_empty());
        Ok(events)
    }

    /// Whether a stream may be asked for. A receiver that is starting accepts
    /// connections for streams long before it can serve them. Together with a
    /// request for standby, those can crash it, and then every time it starts.
    ///
    /// `suspicious` says that a stream has just failed or ended by itself.
    pub fn check_ready(&self, suspicious: bool) -> Result<()> {
        self.check_settled(suspicious, SETTLE_TIME)
    }

    fn check_settled(&self, suspicious: bool, settle: Duration) -> Result<()> {
        let known = || self.presence.lock().unwrap_or_else(PoisonError::into_inner);
        let before = *known();
        if suspicious || matches!(before, Presence::Away) {
            let client = self.clone().with_limit(PRESENCE_TIMEOUT);
            match client.get::<serde::de::IgnoredAny>("statusinfo", &[]) {
                Err(e @ Error::Http(_)) => {
                    *known() = Presence::Away;
                    return Err(e);
                }
                // Any answer shows that it is there.
                _ if matches!(before, Presence::Away) => *known() = Presence::Back(Instant::now()),
                _ => {}
            }
        }
        let now = *known();
        match now {
            Presence::Back(since) if since.elapsed() < settle => Err(Error::Starting),
            _ => Ok(()),
        }
    }

    /// Like [`Self::open_stream`], but if the receiver's own picture is using the
    /// tuner, puts the receiver in standby to free it. Never does so during a
    /// recording.
    pub fn open_stream_freeing_tuner(
        &self,
        channel: &str,
        mut connected: impl FnMut(Stopper),
    ) -> Result<Stream> {
        let mut attempt = || self.open_stream(channel, &mut connected);
        match attempt() {
            Err(Error::Busy) => {}
            result => return result,
        }
        // Our previous stream may still be letting go of the tuner. That is no
        // reason to switch off someone's television.
        std::thread::sleep(RELEASE_DELAY);
        match attempt() {
            Err(Error::Busy) => {}
            result => return result,
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Status {
            #[serde(deserialize_with = "flag")]
            in_standby: bool,
            #[serde(deserialize_with = "flag")]
            is_recording: bool,
        }
        let status: Status = self.get("statusinfo", &[])?;
        if status.is_recording {
            return Err(Error::Recording);
        }
        if status.in_standby {
            return Err(Error::BusyElsewhere);
        }
        // 5 is standby. 0 would toggle, and could switch the receiver on.
        self.get::<serde::de::IgnoredAny>("powerstate", &[("newstate", "5")])?;
        for _ in 0..RELEASE_ATTEMPTS {
            std::thread::sleep(RELEASE_DELAY);
            match attempt() {
                Err(Error::Busy | Error::NoData) => {}
                result => return result,
            }
        }
        Err(Error::Busy)
    }

    /// Starts streaming a channel. Blocks until the receiver sends data.
    ///
    /// Drop the previous stream first: a receiver with one tuner cannot tune
    /// to a second channel while the first is open.
    ///
    /// `connected` receives a handle that can cancel the wait from another
    /// thread, and end the stream later.
    pub fn open_stream(&self, channel: &str, connected: impl FnOnce(Stopper)) -> Result<Stream> {
        let socket = self.stream_socket()?;
        socket.set_read_timeout(Some(STREAM_TIMEOUT))?;
        connected(Stopper(socket.try_clone()?));
        let path = channel.replace(' ', "%20").replace(['\r', '\n'], "");
        let login = match &self.login {
            Some(login) => format!("Authorization: {login}\r\n"),
            None => String::new(),
        };
        write!(
            &socket,
            "GET /{path} HTTP/1.0\r\nHost: {}\r\nUser-Agent: BoltTV\r\n{login}\r\n",
            self.host
        )?;

        let mut reader = BufReader::with_capacity(64 * 1024, socket.try_clone()?);
        let mut status = String::new();
        // Bounded, so a misbehaving server cannot fill memory with headers.
        let mut head = (&mut reader).take(16 * 1024);
        head.read_line(&mut status)?;
        match status.split_whitespace().nth(1) {
            Some("200") => {}
            Some("401") => return Err(Error::Password { openwebif: false }),
            _ => return Err(Error::Refused(status.trim().to_owned())),
        }
        loop {
            let mut line = String::new();
            if head.read_line(&mut line)? == 0 {
                return Err(Error::NoData);
            }
            if line.trim_end().is_empty() {
                break;
            }
        }
        // A failed tune still answers 200, then closes without sending anything.
        let first = reader.fill_buf()?;
        if first.is_empty() {
            return Err(Error::NoData);
        }
        // With no tuner free, a second error response follows the first.
        if first.starts_with(b"HTTP/") {
            return Err(Error::Busy);
        }
        Ok(Stream { reader, socket })
    }
}

/// A live transport stream. Dropping it frees the tuner.
pub struct Stream {
    reader: BufReader<TcpStream>,
    socket: TcpStream,
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.reader.read(buf)
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // Stoppers may still hold the socket open; close the connection anyway.
        let _ = self.socket.shutdown(Shutdown::Both);
    }
}

/// Ends a stream from another thread, even while it is waiting for data.
pub struct Stopper(TcpStream);

impl Stopper {
    pub fn stop(&self) {
        // Fails only when the connection has already ended.
        let _ = self.0.shutdown(Shutdown::Both);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread::JoinHandle;

    /// Answers one request with `response` and returns the request line.
    fn serve(response: Vec<u8>) -> (u16, JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut lines = BufReader::new(socket.try_clone().unwrap()).lines();
            let request = lines.next().unwrap().unwrap();
            while !lines.next().unwrap().unwrap().is_empty() {}
            socket.write_all(&response).unwrap();
            request
        });
        (port, handle)
    }

    fn json(body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    fn client(port: u16) -> Client {
        Client::new(&format!("http://127.0.0.1:{port}/")).with_stream_port(port)
    }

    #[test]
    fn reads_bouquets_and_skips_what_cannot_be_streamed() {
        let (port, _server) = serve(json(
            r#"{"result":true,"services":[
              {"servicereference":"1:7:1:0:0:0:0:0:0:0:FROM BOUQUET \"a.tv\"","servicename":"Favourites","subservices":[
                {"servicereference":"1:64:0:0:0:0:0:0:0:0::Heading","servicename":"Heading"},
                {"servicereference":"1:0:19:A:B:1:C00000:0:0:0:","servicename":"One HD"},
                {"servicereference":"4097:0:1:0:0:0:0:0:0:0:http%3a//example.com/x","servicename":"Web"}]},
              {"servicereference":"1:7:1:0:0:0:0:0:0:0:FROM BOUQUET \"b.tv\"","servicename":"Empty","subservices":[]}]}"#,
        ));
        let bouquets = client(port).bouquets().unwrap();
        assert_eq!(bouquets.len(), 1);
        assert_eq!(bouquets[0].name, "Favourites");
        assert_eq!(bouquets[0].channels.len(), 1);
        assert_eq!(bouquets[0].channels[0].name, "One HD");
    }

    /// Answers one request with `response` and returns all its headers.
    fn serve_headers(response: Vec<u8>) -> (u16, JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let lines = BufReader::new(socket.try_clone().unwrap()).lines();
            let request = lines.map(|l| l.unwrap()).take_while(|l| !l.is_empty());
            let request = request.collect();
            socket.write_all(&response).unwrap();
            request
        });
        (port, handle)
    }

    #[test]
    fn logs_in_for_the_web_interface_and_streams() {
        let logs_in = |request: Vec<String>| {
            let mut headers = request.iter().filter_map(|line| line.split_once(": "));
            headers.any(|(name, value)| {
                name.eq_ignore_ascii_case("authorization") && value == "Basic cm9vdDpzZWNyZXQ="
            })
        };
        let (port, server) = serve_headers(json(r#"{"events":[]}"#));
        let secret = client(port).with_login("root", "secret");
        secret.guide("1:0:").unwrap();
        assert!(logs_in(server.join().unwrap()));
        let (port, server) = serve_headers(picture());
        let secret = client(port).with_login("root", "secret");
        drop(secret.open_stream("1:0:", |_| ()).unwrap());
        assert!(logs_in(server.join().unwrap()));
        let (port, server) = serve_headers(json(r#"{"events":[]}"#));
        client(port).with_login("", "").guide("1:0:").unwrap();
        let request = server.join().unwrap().join("\n").to_lowercase();
        assert!(!request.contains("authorization"), "{request}");
    }

    #[test]
    fn recognises_a_receiver() {
        let device = |response: Vec<u8>| {
            let (port, _server) = serve(response);
            client(port).device()
        };
        let about = r#"{"info":{"brand":"Zgemma","model":"H11.S","lcd":0}}"#;
        assert_eq!(device(json(about)).unwrap(), "Zgemma H11.S");
        assert_eq!(device(json(r#"{"info":{}}"#)).unwrap(), "Enigma2 receiver");
        for other in [
            json("<html>A printer</html>"),
            json("{}"),
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec(),
        ] {
            assert!(matches!(device(other), Err(Error::NotReceiver)));
        }
        let locked = |realm| {
            format!(
                "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"{realm}\"\r\nContent-Length: 0\r\n\r\n"
            )
            .into_bytes()
        };
        assert!(matches!(
            device(locked("OpenWebif")),
            Err(Error::Password { openwebif: true })
        ));
        assert!(matches!(
            device(locked("Router")),
            Err(Error::Password { openwebif: false })
        ));
    }

    #[test]
    fn asks_for_part_of_a_bouquets_guide() {
        let (port, server) = serve(json(r#"{"events":[]}"#));
        let events = client(port).bouquet_guide("b", 7200, 21_600).unwrap();
        assert!(events.is_empty());
        let request = server.join().unwrap();
        assert!(request.contains("/api/epgmulti?"), "{request}");
        assert!(request.contains("time=7200&endTime=360"), "{request}");
    }

    #[test]
    fn undoes_html_escapes_once() {
        assert_eq!(unescape("Killer&#x27;s Bodyguard"), "Killer's Bodyguard");
        assert_eq!(unescape("&#39;Q&amp;A&#39; &lt;&#xE9;&gt;"), "'Q&A' <é>");
        assert_eq!(unescape("&amp;quot;"), "&quot;");
        assert_eq!(
            unescape("Tom & Jerry; R&B &#0; &é; &"),
            "Tom & Jerry; R&B &#0; &é; &"
        );
    }

    #[test]
    fn reads_events_and_tolerates_missing_guide_data() {
        let (port, server) = serve(json(
            r#"{"events":[
              {"id":null,"begin_timestamp":0,"duration_sec":0,"title":"","shortdesc":"","longdesc":"","sref":"1:0:1:"},
              {"id":null,"begin_timestamp":null,"duration_sec":null,"title":null,"shortdesc":null,"longdesc":null,"sref":"1:0:2:"},
              {"id":7,"begin_timestamp":100,"duration_sec":60,"title":"&quot;Q&amp;A&quot;","shortdesc":"","longdesc":"A\u008aB","sref":"1:0:3:"}]}"#,
        ));
        let events = client(port).now_next("1:7:1:\"a b\"").unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].end(), 160);
        assert_eq!(events[0].description, "A\nB");
        assert_eq!(events[0].title, "\"Q&A\"");
        let request = server.join().unwrap();
        assert!(request.contains("bRef=1"), "{request}");
        assert_eq!(request.split(' ').count(), 3, "unescaped space: {request}");
    }

    #[test]
    fn streams_the_body() {
        let (port, server) =
            serve(b"HTTP/1.0 200 OK\r\nContent-Type: video/mpeg\r\n\r\n\x47abc".to_vec());
        let mut stream = client(port).open_stream("1:0:19:A:", |_| ()).unwrap();
        let mut body = Vec::new();
        stream.read_to_end(&mut body).unwrap();
        assert_eq!(body, b"\x47abc");
        assert_eq!(server.join().unwrap(), "GET /1:0:19:A: HTTP/1.0");
    }

    #[test]
    fn reports_a_failed_tune() {
        let (port, _server) = serve(b"HTTP/1.0 200 OK\r\n\r\n".to_vec());
        assert!(matches!(
            client(port).open_stream("1:0:", |_| ()),
            Err(Error::NoData)
        ));
        let (port, _server) =
            serve(b"HTTP/1.0 200 OK\r\n\r\nHTTP/1.0 400 Bad Request\r\n\r\n".to_vec());
        assert!(matches!(
            client(port).open_stream("1:0:", |_| ()),
            Err(Error::Busy)
        ));
        let (port, _server) = serve(b"HTTP/1.0 401 Unauthorized\r\n\r\n".to_vec());
        assert!(matches!(
            client(port).open_stream("1:0:", |_| ()),
            Err(Error::Password { .. })
        ));
        let (port, _server) = serve(b"HTTP/1.0 500 Oops\r\n\r\n".to_vec());
        assert!(matches!(
            client(port).open_stream("1:0:", |_| ()),
            Err(Error::Refused(_))
        ));
    }

    /// Answers one request with each response, and returns the request lines.
    fn serve_all(responses: Vec<Vec<u8>>) -> (u16, JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let answer = |response: Vec<u8>| {
                let (mut socket, _) = listener.accept().unwrap();
                let mut lines = BufReader::new(socket.try_clone().unwrap()).lines();
                let request = lines.next().unwrap().unwrap();
                while !lines.next().unwrap().unwrap().is_empty() {}
                socket.write_all(&response).unwrap();
                request
            };
            responses.into_iter().map(answer).collect()
        });
        (port, handle)
    }

    fn busy() -> Vec<u8> {
        b"HTTP/1.0 200 OK\r\n\r\nHTTP/1.0 400 Bad Request\r\n\r\n".to_vec()
    }

    fn picture() -> Vec<u8> {
        b"HTTP/1.0 200 OK\r\n\r\n\x47".to_vec()
    }

    fn status(standby: bool, recording: bool) -> Vec<u8> {
        json(&format!(
            r#"{{"inStandby":"{standby}","isRecording":"{recording}"}}"#
        ))
    }

    #[test]
    fn frees_the_tuner_when_the_television_is_using_it() {
        let (port, server) = serve_all(vec![
            busy(),
            busy(),
            status(false, false),
            json(r#"{"instandby":false,"result":true}"#),
            busy(),
            picture(),
        ]);
        client(port)
            .open_stream_freeing_tuner("1:0:", |_| ())
            .unwrap();
        let requests = server.join().unwrap();
        assert!(
            requests[3].contains("/api/powerstate?newstate=5 "),
            "{requests:?}"
        );
    }

    #[test]
    fn leaves_the_television_on_when_standby_is_not_needed_or_no_help() {
        // Each server stops answering after these, so a standby request, which
        // none of them expects, would fail with a different error.
        let (port, _server) = serve_all(vec![busy(), picture()]);
        assert!(
            client(port)
                .open_stream_freeing_tuner("1:0:", |_| ())
                .is_ok()
        );
        let (port, _server) = serve_all(vec![busy(), busy(), status(false, true)]);
        assert!(matches!(
            client(port).open_stream_freeing_tuner("1:0:", |_| ()),
            Err(Error::Recording)
        ));
        let (port, _server) = serve_all(vec![busy(), busy(), status(true, false)]);
        assert!(matches!(
            client(port).open_stream_freeing_tuner("1:0:", |_| ()),
            Err(Error::BusyElsewhere)
        ));
    }

    #[test]
    fn leaves_a_receiver_alone_that_has_just_started() {
        let (port, server) = serve_all(vec![status(true, false)]);
        let client = client(port);
        let settle = Duration::from_millis(200);
        // Nothing is asked without a reason.
        assert!(client.check_settled(false, settle).is_ok());
        assert!(client.check_settled(true, settle).is_ok());
        server.join().unwrap();
        // Now nobody listens there any more.
        let error = client.check_settled(true, settle).unwrap_err();
        assert!(matches!(error, Error::Http(_)));
        assert_eq!(error.to_string(), NO_ANSWER);
        let server = TcpListener::bind(("127.0.0.1", port)).unwrap();
        let answering = std::thread::spawn(move || {
            let (mut socket, _) = server.accept().unwrap();
            let mut lines = BufReader::new(socket.try_clone().unwrap()).lines();
            while !lines.next().unwrap().unwrap().is_empty() {}
            socket.write_all(&status(false, false)).unwrap();
        });
        // Another channel does not get around it.
        let other = client.clone();
        assert!(matches!(
            other.check_settled(false, settle),
            Err(Error::Starting)
        ));
        answering.join().unwrap();
        assert!(matches!(
            client.check_settled(false, settle),
            Err(Error::Starting)
        ));
        std::thread::sleep(settle);
        assert!(client.check_settled(false, settle).is_ok());
    }

    #[test]
    fn stopper_cancels_a_tune_that_never_finishes() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket.write_all(b"HTTP/1.0 200 OK\r\n\r\n").unwrap();
            // Keep the connection open until the client closes it.
            let _ = socket.read_to_end(&mut Vec::new());
        });
        let (send, receive) = std::sync::mpsc::channel();
        let opening = std::thread::spawn(move || {
            client(port)
                .open_stream("1:0:", |stopper| send.send(stopper).unwrap())
                .map(drop)
        });
        let stopper = receive.recv().unwrap();
        std::thread::sleep(Duration::from_millis(50));
        stopper.stop();
        assert!(matches!(opening.join().unwrap(), Err(Error::NoData)));
        server.join().unwrap();
    }
}
