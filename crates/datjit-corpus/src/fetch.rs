//! Shared download and parsing helpers of the corpus updaters.
//!
//! Every read is bounded, and a transport, decompression or syntax error is an error: a
//! download that breaks off must never look like a short but complete dataset.

use std::io::{self, BufRead, BufReader, Read};
use std::time::Duration;

use datjit_core::error::DatjitError;
use quick_xml::events::{BytesStart, Event};
use reqwest::blocking::Client;
use serde_json::Value as Json;

/// Largest response body held in memory.
pub(crate) const MAX_DOWNLOAD_BYTES: u64 = 256 * 1024 * 1024;
/// Largest archive member held in memory after unpacking.
const MAX_UNPACKED_BYTES: u64 = 1024 * 1024 * 1024;
/// Most bytes read from one decompressed stream.
const MAX_STREAM_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Longest line of a line-based stream.
const MAX_LINE_BYTES: u64 = 16 * 1024 * 1024;

const USER_AGENT: &str = concat!("datjit/", env!("CARGO_PKG_VERSION"));
/// Names the project, never a user, to services that ask for a contact.
const CONTACT_USER_AGENT: &str = concat!(
    "datjit/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/periplon/datjit)"
);

pub(crate) fn corpus_error(message: impl Into<String>) -> DatjitError {
    DatjitError::Corpus(message.into())
}

/// HTTP client of one update run.
pub(crate) struct Fetcher<'a> {
    client: Client,
    progress: &'a dyn Fn(&str),
    /// Local server that stands in for every `https://` host.
    #[cfg(test)]
    pub(crate) origin: Option<String>,
}

impl<'a> Fetcher<'a> {
    pub(crate) fn new(timeout: Duration, progress: &'a dyn Fn(&str)) -> Result<Self, DatjitError> {
        let client = Client::builder()
            .timeout(timeout)
            .user_agent(USER_AGENT)
            .build()
            .map_err(|e| corpus_error(format!("create HTTP client: {e}")))?;
        Ok(Self {
            client,
            progress,
            #[cfg(test)]
            origin: None,
        })
    }

    /// Report progress to the caller of the update.
    pub(crate) fn note(&self, message: &str) {
        (self.progress)(message);
    }

    /// GET `url` and return the body if the status is a success and the body is not a web page,
    /// which is how some services refuse a request or say that a file is gone.
    fn open(&self, url: &str, user_agent: &str) -> Result<impl Read, DatjitError> {
        let shown = shown_url(url)?;
        let target = url.to_string();
        #[cfg(test)]
        let target = match (&self.origin, url.strip_prefix("https://")) {
            (Some(origin), Some(rest)) => format!("{origin}/{rest}"),
            _ => target,
        };
        let mut response = self
            .client
            .get(target)
            .header(reqwest::header::USER_AGENT, user_agent)
            .send()
            .map_err(|e| corpus_error(format!("download {shown}: {}", root_cause(&e))))?;
        let status = response.status();
        if !status.is_success() {
            return Err(corpus_error(format!("HTTP {status} for {shown}")));
        }
        let mut start = Vec::new();
        (&mut response)
            .take(1024)
            .read_to_end(&mut start)
            .map_err(|e| corpus_error(format!("read download: {e}")))?;
        if is_html(&start) {
            return Err(corpus_error(format!(
                "{shown} answered with an HTML page instead of data (HTTP {status})"
            )));
        }
        Ok(io::Cursor::new(start).chain(response))
    }

    /// Download `url` into memory, up to `limit` bytes.
    pub(crate) fn get_capped(&self, url: &str, limit: u64) -> Result<Vec<u8>, DatjitError> {
        read_all(self.open(url, USER_AGENT)?, limit)
    }

    pub(crate) fn get(&self, url: &str) -> Result<Vec<u8>, DatjitError> {
        self.get_capped(url, MAX_DOWNLOAD_BYTES)
    }

    /// [`Self::get`] for services that ask clients to name a contact.
    pub(crate) fn get_with_contact(&self, url: &str) -> Result<Vec<u8>, DatjitError> {
        read_all(self.open(url, CONTACT_USER_AGENT)?, MAX_DOWNLOAD_BYTES)
    }

    pub(crate) fn text(&self, url: &str) -> Result<String, DatjitError> {
        Ok(lossy(self.get(url)?))
    }

    pub(crate) fn json(&self, url: &str) -> Result<Json, DatjitError> {
        parse_json(&self.get(url)?)
    }

    /// First member of the ZIP archive at `url` whose lower-case name satisfies `wanted`.
    pub(crate) fn unzip(
        &self,
        url: &str,
        wanted: impl Fn(&str) -> bool,
    ) -> Result<String, DatjitError> {
        Zip::new(self.get(url)?)?.member(wanted)
    }

    /// Decompressed stream of the gzip file at `url`.
    pub(crate) fn gunzip(&self, url: &str) -> Result<impl BufRead, DatjitError> {
        let raw = flate2::read::MultiGzDecoder::new(self.open(url, USER_AGENT)?);
        Ok(BufReader::new(Capped::new(raw, MAX_STREAM_BYTES)))
    }

    /// Decompressed stream of the bzip2 file at `url`.
    pub(crate) fn bunzip2(&self, url: &str) -> Result<impl BufRead, DatjitError> {
        let raw = bzip2::read::MultiBzDecoder::new(self.open(url, USER_AGENT)?);
        Ok(BufReader::new(Capped::new(raw, MAX_STREAM_BYTES)))
    }
}

/// Whether a download that begins with `start` is a web page.
fn is_html(start: &[u8]) -> bool {
    let text = String::from_utf8_lossy(start).to_ascii_lowercase();
    text.trim_start_matches('\u{feff}')
        .trim_start()
        .starts_with('<')
        && (text.contains("<!doctype html") || text.contains("<html"))
}

/// `url` as error messages show it: without user info, query and fragment, which can hold
/// credentials. Fails unless `url` is an HTTP URL that names a host where it is written; the
/// URL parser would read `https:///list.json` as host `list.json`.
fn shown_url(url: &str) -> Result<String, DatjitError> {
    let invalid = || corpus_error("invalid URL: expected an http:// or https:// URL with a host");
    let (scheme, rest) = url.split_once("://").ok_or_else(invalid)?;
    if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https")
        || rest.starts_with(['/', '\\'])
        || rest.contains(|c: char| c.is_control())
    {
        return Err(invalid());
    }
    let parsed = reqwest::Url::parse(url).map_err(|_| invalid())?;
    Ok(format!(
        "{}{}",
        parsed.origin().ascii_serialization(),
        parsed.path()
    ))
}

/// Innermost cause of `error`; the outer messages only repeat the URL.
fn root_cause(error: &reqwest::Error) -> String {
    let mut cause: &dyn std::error::Error = error;
    while let Some(source) = cause.source() {
        cause = source;
    }
    match cause.downcast_ref::<reqwest::Error>() {
        Some(_) if error.is_timeout() => "timed out".into(),
        Some(_) => "request failed".into(),
        None => cause.to_string(),
    }
}

/// Reader that fails, instead of ending early, once `left` bytes have been read.
struct Capped<R> {
    inner: R,
    limit: u64,
    left: u64,
}

impl<R: Read> Capped<R> {
    fn new(inner: R, limit: u64) -> Self {
        Self {
            inner,
            limit,
            left: limit,
        }
    }
}

impl<R: Read> Read for Capped<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.left == 0 && !buf.is_empty() {
            return match self.inner.read(&mut [0])? {
                0 => Ok(0),
                _ => Err(io::Error::other(format!(
                    "data exceeds the {} byte limit",
                    self.limit
                ))),
            };
        }
        let max = usize::try_from(self.left).map_or(buf.len(), |left| left.min(buf.len()));
        let n = self.inner.read(&mut buf[..max])?;
        self.left -= n as u64;
        Ok(n)
    }
}

fn read_all(reader: impl Read, limit: u64) -> Result<Vec<u8>, DatjitError> {
    let mut data = Vec::new();
    Capped::new(reader, limit)
        .read_to_end(&mut data)
        .map_err(|e| corpus_error(format!("read download: {e}")))?;
    Ok(data)
}

fn lossy(data: Vec<u8>) -> String {
    String::from_utf8(data).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

pub(crate) fn parse_json(data: &[u8]) -> Result<Json, DatjitError> {
    serde_json::from_slice(data).map_err(|e| corpus_error(format!("parse JSON: {e}")))
}

/// String at a JSON pointer of `value`, or `""`.
pub(crate) fn str_at<'v>(value: &'v Json, pointer: &str) -> &'v str {
    value.pointer(pointer).and_then(Json::as_str).unwrap_or("")
}

/// ZIP archive held in memory.
pub(crate) struct Zip(zip::ZipArchive<io::Cursor<Vec<u8>>>);

impl Zip {
    pub(crate) fn new(data: Vec<u8>) -> Result<Self, DatjitError> {
        zip::ZipArchive::new(io::Cursor::new(data))
            .map(Self)
            .map_err(|e| corpus_error(format!("open ZIP archive: {e}")))
    }

    /// First member whose lower-case name satisfies `wanted`.
    pub(crate) fn member(&mut self, wanted: impl Fn(&str) -> bool) -> Result<String, DatjitError> {
        for i in 0..self.0.len() {
            let file = self
                .0
                .by_index(i)
                .map_err(|e| corpus_error(format!("read ZIP archive: {e}")))?;
            if wanted(&file.name().to_lowercase()) {
                return read_all(file, MAX_UNPACKED_BYTES).map(lossy);
            }
        }
        Err(corpus_error("ZIP archive lacks the expected file"))
    }
}

/// Lines of `reader`. A line that is not UTF-8 is skipped; any read error ends the stream
/// with an error.
pub(crate) fn lines(mut reader: impl BufRead) -> impl Iterator<Item = Result<String, DatjitError>> {
    let mut done = false;
    std::iter::from_fn(move || {
        while !done {
            let mut line = Vec::new();
            let read = reader
                .by_ref()
                .take(MAX_LINE_BYTES + 1)
                .read_until(b'\n', &mut line);
            match read {
                Ok(0) => done = true,
                Ok(n) if n as u64 > MAX_LINE_BYTES => {
                    done = true;
                    return Some(Err(corpus_error("download has an overlong line")));
                }
                Ok(_) => {
                    if let Ok(mut line) = String::from_utf8(line) {
                        line.truncate(line.trim_end_matches(['\r', '\n']).len());
                        return Some(Ok(line));
                    }
                }
                Err(e) => {
                    done = true;
                    return Some(Err(corpus_error(format!("read download: {e}"))));
                }
            }
        }
        None
    })
}

/// Column names of a delimited file.
pub(crate) struct Header(Vec<String>);

impl Header {
    /// Column of a tab-separated header `line`.
    pub(crate) fn from_tsv(line: &str) -> Self {
        Self(line.split('\t').map(str::to_string).collect())
    }

    /// First column whose lower-case name satisfies `wanted`.
    pub(crate) fn find(&self, wanted: impl Fn(&str) -> bool) -> Option<usize> {
        self.0.iter().position(|h| wanted(&h.trim().to_lowercase()))
    }

    /// Column with exactly this name, ignoring case.
    pub(crate) fn get(&self, name: &str) -> Option<usize> {
        self.find(|h| h == name)
    }

    /// Like [`Self::get`], but a missing column is an error.
    pub(crate) fn need(&self, name: &str) -> Result<usize, DatjitError> {
        self.get(name)
            .ok_or_else(|| corpus_error(format!("download has no `{name}` column")))
    }
}

/// Trimmed cell of a CSV record, or `""`.
pub(crate) fn cell(record: &csv::StringRecord, column: Option<usize>) -> &str {
    column.and_then(|i| record.get(i)).unwrap_or("").trim()
}

/// Header and records of a delimited text.
pub(crate) fn csv_table(
    text: &str,
    delimiter: u8,
) -> Result<(Header, Vec<csv::StringRecord>), DatjitError> {
    let csv_error = |e: csv::Error| corpus_error(format!("parse CSV: {e}"));
    let mut reader = csv::ReaderBuilder::new()
        .flexible(true)
        .delimiter(delimiter)
        .from_reader(text.trim_start_matches('\u{feff}').as_bytes());
    let header = reader.headers().map_err(csv_error)?;
    let header = Header(header.iter().map(str::to_string).collect());
    let records = reader.records().collect::<Result<_, _>>();
    Ok((header, records.map_err(csv_error)?))
}

/// One element found by [`xml_records`].
#[derive(Default)]
pub(crate) struct XmlRecord {
    /// `id` attribute of the enclosing element.
    pub(crate) parent_id: String,
    pub(crate) attributes: Vec<(String, String)>,
    pub(crate) children: Vec<XmlChild>,
}

/// Direct child of an [`XmlRecord`].
#[derive(Default)]
pub(crate) struct XmlChild {
    pub(crate) name: String,
    pub(crate) attributes: Vec<(String, String)>,
    /// Text of the child and everything below it.
    pub(crate) text: String,
}

fn attribute<'a>(attributes: &'a [(String, String)], name: &str) -> &'a str {
    let found = attributes.iter().find(|(key, _)| key == name);
    found.map_or("", |(_, value)| value.as_str())
}

impl XmlRecord {
    pub(crate) fn attribute(&self, name: &str) -> &str {
        attribute(&self.attributes, name)
    }

    /// Trimmed text of the first direct child called `name`, or `""`.
    pub(crate) fn text(&self, name: &str) -> &str {
        let child = self.children.iter().find(|c| c.name == name);
        child.map_or("", |c| c.text.trim())
    }
}

impl XmlChild {
    pub(crate) fn attribute(&self, name: &str) -> &str {
        attribute(&self.attributes, name)
    }
}

/// Pass every outermost `<tag>` element to `each` until it returns `false`. Elements of the
/// same name nested inside one belong to it. Malformed or unfinished XML is an error.
pub(crate) fn xml_records(
    source: impl BufRead,
    tag: &str,
    mut each: impl FnMut(XmlRecord) -> bool,
) -> Result<(), DatjitError> {
    let xml_error = |e: String| corpus_error(format!("parse XML: {e}"));
    let start = |e: &BytesStart| -> Result<(String, Vec<(String, String)>), DatjitError> {
        let name = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
        let mut attributes = Vec::new();
        for a in e.attributes() {
            let a = a.map_err(|e| xml_error(e.to_string()))?;
            let value = a.unescape_value().map_err(|e| xml_error(e.to_string()))?;
            let key = String::from_utf8_lossy(a.key.local_name().as_ref()).into_owned();
            attributes.push((key, value.into_owned()));
        }
        Ok((name, attributes))
    };

    let mut reader = quick_xml::Reader::from_reader(source);
    reader.config_mut().expand_empty_elements = true;
    let mut buf = Vec::new();
    // `id` attributes of the open elements outside a record.
    let mut open: Vec<String> = Vec::new();
    let mut record: Option<XmlRecord> = None;
    // Open elements inside the record.
    let mut depth = 0usize;
    loop {
        let event = reader.read_event_into(&mut buf);
        match event.map_err(|e| xml_error(e.to_string()))? {
            Event::Start(e) => {
                let (name, attributes) = start(&e)?;
                if let Some(record) = &mut record {
                    if depth == 0 {
                        record.children.push(XmlChild {
                            name,
                            attributes,
                            text: String::new(),
                        });
                    }
                    depth += 1;
                } else if name == tag {
                    record = Some(XmlRecord {
                        parent_id: open.last().cloned().unwrap_or_default(),
                        attributes,
                        children: Vec::new(),
                    });
                } else {
                    open.push(attribute(&attributes, "id").to_string());
                }
            }
            Event::End(_) if depth > 0 => depth -= 1,
            Event::End(_) => match record.take() {
                Some(record) => {
                    if !each(record) {
                        return Ok(());
                    }
                }
                None => {
                    open.pop();
                }
            },
            Event::Text(e) if depth > 0 => {
                let text = e.unescape().map_err(|e| xml_error(e.to_string()))?;
                if let Some(child) = record.as_mut().and_then(|r| r.children.last_mut()) {
                    child.text.push_str(&text);
                }
            }
            Event::CData(e) if depth > 0 => {
                if let Some(child) = record.as_mut().and_then(|r| r.children.last_mut()) {
                    child.text.push_str(&String::from_utf8_lossy(&e));
                }
            }
            Event::Eof if record.is_some() || !open.is_empty() => {
                return Err(xml_error("document ends inside an element".into()));
            }
            Event::Eof => return Ok(()),
            _ => {}
        }
        buf.clear();
    }
}

/// Local HTTP server for tests: serves fixed responses by path prefix.
#[cfg(test)]
pub(crate) mod test_server {
    use std::io::{BufRead, BufReader, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;

    /// Response for request targets that start with `path`.
    pub(crate) struct Route {
        path: String,
        status: u16,
        body: Vec<u8>,
        /// Announced length beyond the bytes sent, as in a connection that breaks off.
        missing: usize,
    }

    impl Route {
        pub(crate) fn new(path: &str, body: impl Into<Vec<u8>>) -> Self {
            Self {
                path: path.into(),
                status: 200,
                body: body.into(),
                missing: 0,
            }
        }

        pub(crate) fn status(mut self, status: u16) -> Self {
            self.status = status;
            self
        }

        pub(crate) fn cut_off(mut self) -> Self {
            self.missing = 1000;
            self
        }
    }

    pub(crate) struct TestServer {
        addr: SocketAddr,
        user_agents: Arc<Mutex<Vec<String>>>,
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl TestServer {
        /// The first route that matches a request answers it; others get status 404.
        pub(crate) fn start(routes: Vec<Route>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let stopped = Arc::clone(&stop);
            let user_agents = Arc::new(Mutex::new(Vec::new()));
            let seen = Arc::clone(&user_agents);
            let thread = std::thread::spawn(move || {
                for stream in listener.incoming() {
                    if stopped.load(Ordering::SeqCst) {
                        break;
                    }
                    if let Ok(stream) = stream {
                        answer(stream, &routes, &seen);
                    }
                }
            });
            Self {
                addr,
                user_agents,
                stop,
                thread: Some(thread),
            }
        }

        pub(crate) fn origin(&self) -> String {
            format!("http://{}", self.addr)
        }

        /// `User-Agent` of every request so far.
        pub(crate) fn user_agents(&self) -> Vec<String> {
            self.user_agents.lock().unwrap().clone()
        }
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            let _ = TcpStream::connect(self.addr);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn answer(mut stream: TcpStream, routes: &[Route], user_agents: &Mutex<Vec<String>>) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut request = String::new();
        reader.read_line(&mut request).unwrap_or(0);
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 2 {
            if let Some(("user-agent", value)) = line.to_lowercase().trim().split_once(": ") {
                user_agents.lock().unwrap().push(value.to_string());
            }
            line.clear();
        }
        let target = request.split(' ').nth(1).unwrap_or("/");
        let route = routes.iter().find(|r| target.starts_with(&r.path));
        let (status, body, missing) =
            route.map_or((404, &[][..], 0), |r| (r.status, &r.body[..], r.missing));
        let head = format!(
            "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len() + missing
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(body);
    }
}

#[cfg(test)]
mod tests {
    use super::test_server::{Route, TestServer};
    use super::*;
    use std::io::{Cursor, Write};

    fn fetcher(server: &TestServer) -> Fetcher<'static> {
        let mut fetch = Fetcher::new(Duration::from_secs(10), &|_| {}).unwrap();
        fetch.origin = Some(server.origin());
        fetch
    }

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn test_streams_end_with_an_error_when_cut_off_or_not_compressed() {
        let whole = gzip("line of text\n".repeat(5000).as_bytes());
        let server = TestServer::start(vec![
            Route::new("/a.test/whole.gz", whole.clone()),
            Route::new("/a.test/short.gz", &whole[..whole.len() / 2]),
            Route::new("/a.test/cut.gz", &whole[..whole.len() / 2]).cut_off(),
            Route::new("/a.test/page.gz", "<html>sign in</html>"),
        ]);
        let fetch = fetcher(&server);
        let read = |name: &str| -> Result<Vec<String>, DatjitError> {
            lines(fetch.gunzip(&format!("https://a.test/{name}"))?).collect()
        };
        assert_eq!(read("whole.gz").unwrap().len(), 5000);
        for name in ["short.gz", "cut.gz", "page.gz"] {
            assert!(read(name).is_err(), "{name}");
        }
    }

    #[test]
    fn test_multi_member_streams_are_read_to_the_end() {
        let body = [gzip(b"one\n"), gzip(b"two\n")].concat();
        let server = TestServer::start(vec![Route::new("/a.test/", body)]);
        let read: Result<Vec<_>, _> =
            lines(fetcher(&server).gunzip("https://a.test/x.gz").unwrap()).collect();
        assert_eq!(read.unwrap(), ["one", "two"]);
    }

    #[test]
    fn test_errors_name_the_url_without_its_query() {
        let server = TestServer::start(vec![Route::new("/a.test/cut", "abc").cut_off()]);
        let fetch = fetcher(&server);
        let err = fetch.get("https://a.test/no?key=secret").unwrap_err();
        let err = err.to_string();
        assert!(
            err.contains("404") && err.contains("https://a.test/no"),
            "{err}"
        );
        assert!(!err.contains("secret"), "{err}");
        assert!(fetch.get("https://a.test/cut").is_err());

        let err = fetch.get("http://127.0.0.1:1/no?key=secret").unwrap_err();
        assert!(!err.to_string().contains("secret"), "{err}");
    }

    #[test]
    fn test_errors_hide_credentials_in_the_url() {
        let server = TestServer::start(vec![]);
        let fetch = fetcher(&server);
        let host = server.origin().replace("http://", "");
        for url in [
            format!("http://me:secret@{host}/no"),
            format!("http://secret@{host}/no#secret"),
            "http://me:secret@127.0.0.1:1/no".into(),
            "http://me:secret@127.0.0.1:port/no".into(),
            "http://me:secret@/no".into(),
            "me:secret@127.0.0.1/no".into(),
        ] {
            let err = fetch.get(&url).unwrap_err().to_string();
            assert!(!err.contains("secret"), "{err}");
        }
    }

    #[test]
    fn test_url_without_a_host_is_refused() {
        let fetch = Fetcher::new(Duration::from_secs(1), &|_| {}).unwrap();
        for url in ["https:///list.json", "http:/list.json", "/list.json", ""] {
            let err = fetch.get(url).unwrap_err().to_string();
            assert!(err.contains("URL with a host"), "{url}: {err}");
        }
    }

    #[test]
    fn test_reads_are_capped_with_an_error() {
        assert_eq!(read_all(Cursor::new([7u8; 10]), 10).unwrap().len(), 10);
        let err = read_all(Cursor::new([7u8; 11]), 10).unwrap_err();
        assert!(err.to_string().contains("10 byte limit"), "{err}");
    }

    #[test]
    fn test_lines_skip_only_invalid_utf8() {
        let read: Result<Vec<_>, _> = lines(Cursor::new(b"a\r\n\xff\xfe\n\nb")).collect();
        assert_eq!(read.unwrap(), ["a", "", "b"]);
    }

    #[test]
    fn test_xml_records_keep_direct_children_apart_from_nested_ones() {
        let xml = r#"<all><label id="7"><id>1</id><name>Planet &amp; E</name>
            <sub><label id="8"><name>Inner</name></label></sub><name/></label></all>"#;
        let mut found = Vec::new();
        xml_records(xml.as_bytes(), "label", |r| {
            found.push((r.attribute("id").to_string(), r.text("name").to_string()));
            true
        })
        .unwrap();
        assert_eq!(found, [("7".to_string(), "Planet & E".to_string())]);
    }

    #[test]
    fn test_unfinished_or_mismatched_xml_is_an_error() {
        for xml in ["<a><b>x</b>", "<a><b>x</a>", "<html><br></html>"] {
            assert!(xml_records(xml.as_bytes(), "b", |_| true).is_err(), "{xml}");
        }
    }
}
