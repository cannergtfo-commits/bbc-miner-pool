//! Minimal HTTP/1.1 client helpers for the loopback node: Content-Length and chunked
//! bodies, bounded reads, no redirects.

use std::io::Read;

/// Largest HTTP header block accepted from the node.
pub const MAX_HEADER_BYTES: usize = 16 * 1024;

/// Parsed HTTP response head.
#[derive(Clone, Debug)]
pub struct ResponseHead {
    /// Status code.
    pub status: u16,
    /// `Content-Length`, if present.
    pub content_length: Option<usize>,
    /// Whether the body is chunked.
    pub chunked: bool,
}

fn find_headers_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
}

/// Read until the header terminator, returning `(head, leftover_body_bytes)`.
pub fn read_head<R: Read>(r: &mut R, max_body: usize) -> Result<(ResponseHead, Vec<u8>), String> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    loop {
        if let Some(end) = find_headers_end(&buf) {
            let head = parse_head(&buf[..end])?;
            let rest = buf[end..].to_vec();
            if rest.len() > max_body {
                return Err("http body too large".into());
            }
            return Ok((head, rest));
        }
        if buf.len() > MAX_HEADER_BYTES {
            return Err("http headers too large".into());
        }
        let n = r.read(&mut tmp).map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("http closed before headers".into());
        }
        buf.extend_from_slice(&tmp[..n]);
    }
}

fn parse_head(raw: &[u8]) -> Result<ResponseHead, String> {
    let text = std::str::from_utf8(raw).map_err(|_| "http headers not utf-8")?;
    let mut lines = text.split("\r\n");
    let status_line = lines.next().ok_or("missing status line")?;
    let mut parts = status_line.split_whitespace();
    let _http = parts.next().ok_or("bad status line")?;
    let status: u16 = parts
        .next()
        .ok_or("bad status code")?
        .parse()
        .map_err(|_| "bad status code")?;
    let mut content_length = None;
    let mut chunked = false;
    for line in lines {
        if line.is_empty() {
            break;
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim();
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            content_length = Some(value.parse().map_err(|_| "bad content-length")?);
        } else if name.eq_ignore_ascii_case("transfer-encoding")
            && value.to_ascii_lowercase().contains("chunked")
        {
            chunked = true;
        }
    }
    Ok(ResponseHead {
        status,
        content_length,
        chunked,
    })
}

/// Read a full response body using the parsed head and any leftover bytes.
pub fn read_body<R: Read>(
    r: &mut R,
    head: &ResponseHead,
    mut leftover: Vec<u8>,
    max_body: usize,
) -> Result<Vec<u8>, String> {
    if head.chunked {
        return read_chunked(r, leftover, max_body);
    }
    if let Some(len) = head.content_length {
        if len > max_body {
            return Err("http body too large".into());
        }
        while leftover.len() < len {
            let mut tmp = vec![0u8; (len - leftover.len()).min(4096)];
            let n = r.read(&mut tmp).map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("http closed mid-body".into());
            }
            leftover.extend_from_slice(&tmp[..n]);
        }
        leftover.truncate(len);
        return Ok(leftover);
    }
    // Connection: close with no length.
    let mut tmp = [0u8; 4096];
    loop {
        let n = r.read(&mut tmp).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        leftover.extend_from_slice(&tmp[..n]);
        if leftover.len() > max_body {
            return Err("http body too large".into());
        }
    }
    Ok(leftover)
}

fn read_chunked<R: Read>(r: &mut R, mut buf: Vec<u8>, max_body: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let line = read_line_from(r, &mut buf)?;
        let size_txt = line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_txt, 16).map_err(|_| "bad chunk size")?;
        if size == 0 {
            // Trailer + final CRLF; ignore trailers.
            let _ = read_line_from(r, &mut buf);
            return Ok(out);
        }
        if out.len().saturating_add(size) > max_body {
            return Err("http body too large".into());
        }
        while buf.len() < size + 2 {
            let mut tmp = [0u8; 4096];
            let n = r.read(&mut tmp).map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("http closed mid-chunk".into());
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        out.extend_from_slice(&buf[..size]);
        buf.drain(..size + 2);
    }
}

fn read_line_from<R: Read>(r: &mut R, buf: &mut Vec<u8>) -> Result<String, String> {
    loop {
        if let Some(i) = buf.windows(2).position(|w| w == b"\r\n") {
            let line = String::from_utf8_lossy(&buf[..i]).into_owned();
            buf.drain(..i + 2);
            return Ok(line);
        }
        if buf.len() > MAX_HEADER_BYTES {
            return Err("http line too long".into());
        }
        let mut tmp = [0u8; 256];
        let n = r.read(&mut tmp).map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("http closed mid-line".into());
        }
        buf.extend_from_slice(&tmp[..n]);
    }
}

/// Decode as many complete chunks as are already buffered. Used by the SSE reader.
pub fn take_chunked_bytes(
    buf: &mut Vec<u8>,
    out: &mut Vec<u8>,
    max_body: usize,
) -> Result<bool, String> {
    loop {
        let Some(i) = buf.windows(2).position(|w| w == b"\r\n") else {
            return Ok(false);
        };
        let line = String::from_utf8_lossy(&buf[..i]);
        let size_txt = line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_txt, 16).map_err(|_| "bad chunk size")?;
        if buf.len() < i + 2 + size + 2 {
            return Ok(false);
        }
        if size == 0 {
            buf.drain(..i + 2);
            return Ok(true);
        }
        if out.len().saturating_add(size) > max_body {
            return Err("sse buffer".into());
        }
        out.extend_from_slice(&buf[i + 2..i + 2 + size]);
        buf.drain(..i + 2 + size + 2);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn reads_content_length_body() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nabcdXXXX";
        let mut c = Cursor::new(&raw[..]);
        let (head, rest) = read_head(&mut c, 1024).unwrap();
        assert_eq!(head.status, 200);
        let body = read_body(&mut c, &head, rest, 1024).unwrap();
        assert_eq!(body, b"abcd");
    }

    #[test]
    fn reads_chunked_body() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nabcd\r\n0\r\n\r\n";
        let mut c = Cursor::new(&raw[..]);
        let (head, rest) = read_head(&mut c, 1024).unwrap();
        assert!(head.chunked);
        let body = read_body(&mut c, &head, rest, 1024).unwrap();
        assert_eq!(body, b"abcd");
    }
}
