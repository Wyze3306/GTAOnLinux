use crate::{
    http,
    trace::{BLOCK, Rows},
};
use std::{
    fs,
    io::{BufRead, BufReader, Cursor, Write},
    os::unix::net::UnixListener,
    path::PathBuf,
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

pub(super) fn scratch(label: &str) -> PathBuf {
    let time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let path = std::env::temp_dir().join(format!(
        "gta-warm-{label}-{}-{}",
        std::process::id(),
        time.as_nanos()
    ));
    fs::create_dir(&path).unwrap();
    path
}

#[test]
fn partial_writes_paths_and_oversized_rows() {
    let mut rows = Rows::default();
    let mut names = Vec::new();
    let mut consume = |row: crate::trace::Read| names.push(row.name);
    let first = b"# session\n[2,7,\"a";
    rows.drain(&mut Cursor::new(first), false, &mut consume)
        .unwrap();
    let mut rest =
        Vec::from(&b".rpf\",0,1,10]\n[2,7,\"../escape\",0,0,1]\n[2,7,\"off\",0,1048576,1]\n"[..]);
    rest.extend(vec![b'x'; 128 * 1024]);
    rest.extend_from_slice(
        format!("\n[3,7,\"nested/last.rpf\",{BLOCK},{},8]", BLOCK - 2).as_bytes(),
    );
    rows.drain(&mut BufReader::with_capacity(32, &rest[..]), true, consume)
        .unwrap();
    assert_eq!(names, ["a.rpf", "nested/last.rpf"]);
}

#[test]
fn accepts_only_the_requested_speculative_byte() {
    let dir = scratch("http");
    let socket = dir.join("pieces.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let server = thread::spawn(move || {
        // The second request receives the wrong range on both attempts.
        for offset in [7, 8, 8] {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = String::new();
            let mut reader = BufReader::new(&stream);
            while !request.ends_with("\r\n\r\n") {
                assert!(reader.read_line(&mut request).unwrap() > 0);
            }
            assert!(request.starts_with("GET /file/3 HTTP/1.1\r\n"));
            assert!(request.contains("\r\nRange: bytes=7-7\r\n"));
            assert!(request.contains("\r\nX-Read-Ahead: 1\r\n"));
            write!(stream, "HTTP/1.1 206 Partial Content\r\nContent-Length: 1\r\nContent-Range: bytes {offset}-{offset}/10\r\n\r\nx").unwrap();
        }
    });
    let read = || http::get(&socket, "/file/3", 206, Some((7, 10)), 1);
    assert_eq!(read().unwrap(), b"x");
    assert_eq!(read().unwrap_err().kind(), std::io::ErrorKind::InvalidData);
    server.join().unwrap();
    fs::remove_dir_all(dir).unwrap();
}
