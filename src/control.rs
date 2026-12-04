//! Client for LightCraft's control channel (`lightcraft --control PORT`): one JSON object per
//! line each way, `{"id", "method", "params"}` → `{"id", "ok", "result" | "error"}`.
//!
//! Writing through the running app's own registered commands keeps this tool independent of
//! LightCraft's catalog format: the app that owns the library makes every change, shows it, and
//! can undo it.
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

/// Largest reply accepted (a `library.importPreview` of a big folder is tens of MB).
const MAX_REPLY: u64 = 1024 * 1024 * 1024;

pub struct Client {
    addr: String,
    timeout: Duration,
    next_id: u64,
}

impl Client {
    pub fn new(addr: &str, timeout: Duration) -> Self {
        Self {
            addr: addr.to_string(),
            timeout,
            next_id: 1,
        }
    }

    /// One request on its own connection (the server answers one line per request).
    pub fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let addr = self
            .addr
            .to_socket_addrs()
            .with_context(|| format!("control address {}", self.addr))?
            .next()
            .with_context(|| format!("control address {} resolves to nothing", self.addr))?;
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(10)).with_context(|| {
            format!(
                "cannot reach LightCraft at {}: start it with `--control PORT` and open the library",
                self.addr
            )
        })?;
        stream.set_read_timeout(Some(self.timeout))?;
        stream.set_write_timeout(Some(Duration::from_secs(60)))?;
        let mut line = serde_json::to_vec(&json!({"id": id, "method": method, "params": params}))?;
        line.push(b'\n');
        stream.write_all(&line)?;
        stream.flush()?;
        let mut reader = BufReader::new(stream.take(MAX_REPLY));
        let mut reply = Vec::new();
        reader
            .read_until(b'\n', &mut reply)
            .with_context(|| format!("{method}: no reply from LightCraft"))?;
        ensure!(
            reply.last() == Some(&b'\n'),
            "{method}: reply cut short or larger than {MAX_REPLY} bytes"
        );
        let reply: Value = serde_json::from_slice(&reply)
            .with_context(|| format!("{method}: reply is not JSON"))?;
        if reply.get("ok") == Some(&Value::Bool(true)) {
            return Ok(reply.get("result").cloned().unwrap_or(Value::Null));
        }
        let error = reply
            .get("error")
            .map_or_else(|| reply.to_string(), Value::to_string);
        bail!("{method}: {error}")
    }

    /// A registered command (`engine.execute`).
    pub fn execute(&mut self, command: &str, params: Value) -> Result<Value> {
        self.call(
            "engine.execute",
            json!({"command": command, "params": params}),
        )
        .with_context(|| format!("LightCraft command {command}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    /// A server that answers each connection with `reply(request)`.
    fn serve(replies: Vec<Value>) -> (String, std::thread::JoinHandle<Vec<Value>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let handle = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for reply in replies {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let request: Value = serde_json::from_str(&line).unwrap();
                let mut out = stream;
                let mut body = serde_json::to_vec(&reply).unwrap();
                body.push(b'\n');
                out.write_all(&body).unwrap();
                seen.push(request);
            }
            seen
        });
        (addr, handle)
    }

    #[test]
    fn execute_wraps_the_command_and_returns_its_result() {
        let (addr, server) = serve(vec![json!({"id": 1, "ok": true, "result": {"count": 3}})]);
        let mut client = Client::new(&addr, Duration::from_secs(5));
        let result = client
            .execute("library.source", json!({"kind": "all"}))
            .unwrap();
        assert_eq!(result["count"], 3);
        let seen = server.join().unwrap();
        assert_eq!(seen[0]["method"], "engine.execute");
        assert_eq!(seen[0]["params"]["command"], "library.source");
        assert_eq!(seen[0]["params"]["params"]["kind"], "all");
    }

    #[test]
    fn a_refused_command_is_an_error_naming_it() {
        let (addr, server) = serve(vec![
            json!({"id": 1, "ok": false, "error": "no such album"}),
        ]);
        let mut client = Client::new(&addr, Duration::from_secs(5));
        let err = client.execute("album.addPhotos", json!({})).unwrap_err();
        assert!(format!("{err:#}").contains("album.addPhotos"));
        assert!(format!("{err:#}").contains("no such album"));
        server.join().unwrap();
    }

    #[test]
    fn an_unreachable_app_says_how_to_start_it() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        drop(listener);
        let err = Client::new(&addr, Duration::from_secs(1))
            .call("ui.inspect", json!({}))
            .unwrap_err();
        assert!(format!("{err:#}").contains("--control"));
    }
}
