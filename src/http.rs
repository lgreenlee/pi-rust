//! Direct HTTP/1.1 to a validated local inference server. No resolver, proxy, or redirects.
use crate::endpoint::Endpoint;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};

#[derive(Clone, Default)]
pub struct Cancel {
    flag: Arc<AtomicBool>,
    deadline: Option<std::time::Instant>,
    socket: Arc<Mutex<Option<TcpStream>>>,
}
impl Cancel {
    pub fn abort(&self) {
        self.flag.store(true, Ordering::Release);
        if let Some(s) = self.socket.lock().unwrap().as_ref() {
            let _ = s.shutdown(Shutdown::Both);
        }
    }
    pub(crate) fn with_deadline(&self, deadline: std::time::Instant) -> Self {
        Self {
            deadline: Some(deadline),
            ..self.clone()
        }
    }
    pub fn aborted(&self) -> bool {
        self.flag.load(Ordering::Acquire)
            || self
                .deadline
                .is_some_and(|t| std::time::Instant::now() >= t)
    }
    fn attach(&self, s: &TcpStream) -> io::Result<()> {
        let mut slot = self.socket.lock().unwrap();
        if self.aborted() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "aborted"));
        }
        *slot = Some(s.try_clone()?);
        Ok(())
    }
}
struct Active<'a>(&'a Cancel);
impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.0.socket.lock().unwrap().take();
    }
}
use std::time::Duration;

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn line(reader: &mut impl BufRead, remaining: &mut usize) -> io::Result<String> {
    let mut bytes = Vec::new();
    reader
        .take(*remaining as u64)
        .read_until(b'\n', &mut bytes)?;
    *remaining -= bytes.len();
    let line = bytes
        .strip_suffix(b"\r\n")
        .ok_or_else(|| invalid("invalid HTTP framing"))?;
    String::from_utf8(line.to_vec()).map_err(|_| invalid("invalid HTTP header"))
}

fn copy_exact(reader: &mut impl Read, out: &mut impl Write, size: u64) -> io::Result<()> {
    let copied = io::copy(&mut reader.take(size), out)?;
    if copied != size {
        return Err(invalid("incomplete HTTP response body"));
    }
    Ok(())
}

fn decode(mut reader: impl BufRead, output: &mut impl Write) -> io::Result<()> {
    let mut budget = 64 * 1024;
    let status_line = line(&mut reader, &mut budget)?;
    let mut words = status_line.split_ascii_whitespace();
    if !matches!(words.next(), Some("HTTP/1.0" | "HTTP/1.1")) {
        return Err(invalid("invalid HTTP version"));
    }
    let status: u16 = words
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| invalid("invalid HTTP status"))?;
    let mut chunked = false;
    let mut length = None;
    loop {
        let header = line(&mut reader, &mut budget)?;
        if header.is_empty() {
            break;
        }
        let (key, value) = header
            .split_once(':')
            .ok_or_else(|| invalid("invalid HTTP header"))?;
        if key.eq_ignore_ascii_case("transfer-encoding") {
            if chunked || !value.trim().eq_ignore_ascii_case("chunked") {
                return Err(invalid("unsupported transfer encoding"));
            }
            chunked = true;
        }
        if key.eq_ignore_ascii_case("content-length") {
            let size = value
                .trim()
                .parse::<u64>()
                .map_err(|_| invalid("invalid content length"))?;
            if length.replace(size).is_some() {
                return Err(invalid("duplicate content length"));
            }
        }
    }
    if chunked && length.is_some() {
        return Err(invalid("conflicting HTTP body lengths"));
    }
    if !(200..300).contains(&status) {
        let mut message = Vec::new();
        reader.take(2048).read_to_end(&mut message)?;
        return Err(io::Error::other(format!(
            "local model server returned HTTP {status}: {}",
            String::from_utf8_lossy(&message).escape_debug()
        )));
    }
    if chunked {
        loop {
            let header = line(&mut reader, &mut 8192)?;
            let hex = header.split(';').next().unwrap_or_default();
            let size =
                u64::from_str_radix(hex, 16).map_err(|_| invalid("invalid HTTP chunk size"))?;
            if size == 0 {
                while !line(&mut reader, &mut budget)?.is_empty() {}
                break;
            }
            copy_exact(&mut reader, output, size)?;
            output.flush()?;
            if !line(&mut reader, &mut 2)?.is_empty() {
                return Err(invalid("invalid HTTP chunk terminator"));
            }
        }
    } else if let Some(size) = length {
        copy_exact(&mut reader, output, size)?;
    } else {
        io::copy(&mut reader, output)?;
    }
    output.flush()
}

impl Endpoint {
    pub fn request(
        &self,
        route: &str,
        body: Option<&[u8]>,
        output: &mut impl Write,
    ) -> io::Result<()> {
        self.exchange(
            route,
            if body.is_some() { "POST" } else { "GET" },
            body,
            &[],
            &Cancel::default(),
            output,
        )
    }

    pub fn exchange(
        &self,
        route: &str,
        method: &str,
        body: Option<&[u8]>,
        headers: &[(String, String)],
        cancel: &Cancel,
        output: &mut impl Write,
    ) -> io::Result<()> {
        if !matches!(method, "GET" | "POST" | "DELETE" | "PUT" | "PATCH")
            || route.is_empty()
            || !route
                .bytes()
                .all(|b| b.is_ascii_graphic() && b != b'#' && b != b'\\')
        {
            return Err(invalid("invalid local HTTP request"));
        }
        let mut stream = TcpStream::connect_timeout(&self.address, Duration::from_secs(5))?;
        cancel.attach(&stream)?;
        let _active = Active(cancel);
        stream.set_read_timeout(Some(Duration::from_secs(if method == "GET" {
            5
        } else {
            600
        })))?;
        stream.set_write_timeout(Some(Duration::from_secs(60)))?;
        let path = if self.prefix.is_empty() {
            format!("/{route}")
        } else {
            format!("/{}/{route}", self.prefix)
        };
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n",
            self.address
        )?;
        for (name, value) in headers {
            if !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                || name.is_empty()
                || value.bytes().any(|b| !(32..127).contains(&b))
            {
                return Err(invalid("invalid request header"));
            }
            if matches!(
                name.to_ascii_lowercase().as_str(),
                "host"
                    | "content-length"
                    | "content-type"
                    | "connection"
                    | "transfer-encoding"
                    | "upgrade"
                    | "proxy-authorization"
                    | "accept-encoding"
                    | "expect"
            ) {
                continue;
            }
            write!(stream, "{name}: {value}\r\n")?;
        }
        if let Some(body) = body {
            write!(
                stream,
                "Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )?;
            stream.write_all(body)?;
        } else {
            stream.write_all(b"\r\n")?;
        }
        decode(BufReader::new(stream), output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retains_streamed_bytes_across_chunk_boundaries() {
        let mut output = Vec::new();
        decode(&b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nab\r\n3;ext=1\r\ncde\r\n0\r\nX-End: true\r\n\r\n"[..], &mut output).unwrap();
        assert_eq!(output, b"abcde");
    }
    #[test]
    fn rejects_truncation_redirects_and_ambiguous_framing() {
        for response in [
            "HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nx",
            "HTTP/1.1 302 Found\r\nLocation: http://example.org\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nTransfer-Encoding: chunked\r\n\r\n",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\na",
        ] {
            assert!(decode(response.as_bytes(), &mut Vec::new()).is_err());
        }
    }
}
