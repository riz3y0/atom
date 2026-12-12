//! Shared request policy. Keep error bodies for provider retries and diagnostics.
use std::time::Duration;
use ureq::{Body, ResponseExt, http};

#[derive(Clone)]
pub struct Client(ureq::Agent);
impl Client {
    pub fn new(config: ureq::config::Config) -> Self {
        Self(ureq::Agent::new_with_config(config))
    }
    pub fn request(&self, method: &str, url: &str) -> Request {
        let url = url.split('#').next().unwrap_or(url);
        Request {
            client: self.clone(),
            builder: http::Request::builder().method(method).uri(url),
            timeout: None,
        }
    }
    pub fn get(&self, url: &str) -> Request {
        self.request("GET", url)
    }
    pub fn post(&self, url: &str) -> Request {
        self.request("POST", url)
    }
    pub fn head(&self, url: &str) -> Request {
        self.request("HEAD", url)
    }
}
pub struct Request {
    client: Client,
    builder: http::request::Builder,
    timeout: Option<Duration>,
}
impl Request {
    pub fn set(mut self, key: &str, value: &str) -> Self {
        if let Some(h) = self.builder.headers_mut() {
            h.remove(key);
        }
        self.builder = self.builder.header(key, value);
        self
    }
    pub fn timeout(mut self, d: Duration) -> Self {
        self.timeout = Some(d);
        self
    }
    pub fn call(self) -> Result<Response, Error> {
        self.execute(())
    }
    pub fn send_string(self, body: &str) -> Result<Response, Error> {
        self.execute(body)
    }
    fn execute(self, body: impl ureq::AsSendBody) -> Result<Response, Error> {
        let req = self.builder.body(body).map_err(ureq::Error::Http)?;
        let agent = &self.client.0;
        let req = match self.timeout {
            Some(d) => agent.configure_request(req).timeout_global(Some(d)).build(),
            None => req,
        };
        let r = Response(agent.run(req)?);
        if r.status() >= 400 {
            Err(Error::Status(r.status(), r))
        } else {
            Ok(r)
        }
    }
}
#[derive(Debug)]
pub struct Response(http::Response<Body>);
impl Response {
    pub fn status(&self) -> u16 {
        self.0.status().as_u16()
    }
    pub fn get_url(&self) -> &http::Uri {
        self.0.get_uri()
    }
    pub fn header(&self, name: &str) -> Option<&str> {
        self.0.headers().get(name)?.to_str().ok()
    }
    pub fn content_type(&self) -> &str {
        self.header("content-type")
            .unwrap_or("text/plain")
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
    }
    pub fn into_reader(self) -> impl std::io::Read + Send + 'static {
        self.0.into_body().into_reader()
    }
    pub fn into_string(self) -> Result<String, ureq::Error> {
        self.0
            .into_body()
            .into_with_config()
            .limit(10 << 20)
            .read_to_string()
    }
}
#[derive(Debug)]
pub enum Error {
    Status(u16, Response),
    Transport(ureq::Error),
}
impl From<ureq::Error> for Error {
    fn from(e: ureq::Error) -> Self {
        Self::Transport(e)
    }
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(e) => write!(f, "{e}"),
            Self::Status(code, _) => write!(f, "HTTP {code}"),
        }
    }
}
