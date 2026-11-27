use std::{
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::net::UnixStream,
    path::Path,
    time::Duration,
};

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

/// The private piece server uses fixed-length HTTP responses on a Unix socket.
pub fn get(
    socket: &Path,
    resource: &str,
    expected: u16,
    byte: Option<(u64, u64)>,
    max: usize,
) -> io::Result<Vec<u8>> {
    let request = || {
        let mut stream = UnixStream::connect(socket)?;
        let timeout = Some(Duration::from_secs(190));
        stream.set_read_timeout(timeout)?;
        stream.set_write_timeout(timeout)?;
        write!(
            stream,
            "GET {resource} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n"
        )?;
        if let Some((offset, _)) = byte {
            write!(
                stream,
                "Range: bytes={offset}-{offset}\r\nX-Read-Ahead: 1\r\n"
            )?;
        }
        stream.write_all(b"\r\n")?;
        let mut reader = BufReader::new(stream);
        let mut head = Vec::with_capacity(512);
        const MAX_HEADER: usize = 16 * 1024;
        loop {
            let from = head.len();
            let n = (&mut reader)
                .take((MAX_HEADER - from) as u64)
                .read_until(b'\n', &mut head)?;
            if n == 0 || head.len() == MAX_HEADER {
                return Err(invalid("Invalid or oversized HTTP response headers"));
            }
            if &head[from..] == b"\r\n" {
                break;
            }
        }
        let mut fields = [httparse::EMPTY_HEADER; 64];
        let mut response = httparse::Response::new(&mut fields);
        if !response
            .parse(&head)
            .map_err(|e| invalid(e.to_string()))?
            .is_complete()
            || response.code != Some(expected)
        {
            return Err(invalid(format!(
                "Storage returned HTTP {:?}",
                response.code
            )));
        }
        let header = |name: &str| {
            response
                .headers
                .iter()
                .find(|h| h.name.eq_ignore_ascii_case(name))
                .and_then(|h| std::str::from_utf8(h.value).ok())
        };
        let size = header("Content-Length")
            .and_then(|n| n.parse::<usize>().ok())
            .filter(|&n| n <= max)
            .ok_or_else(|| invalid("Invalid storage response length"))?;
        if let Some((offset, total)) = byte
            && (size != 1
                || header("Content-Range")
                    != Some(format!("bytes {offset}-{offset}/{total}").as_str()))
        {
            return Err(invalid("Storage returned a different range"));
        }
        let mut body = vec![0; size];
        reader.read_exact(&mut body)?;
        Ok(body)
    };
    request().or_else(|_| request())
}
