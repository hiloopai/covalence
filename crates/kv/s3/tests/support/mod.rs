//! A raw HTTP fake for checking exact S3 requests.

use std::{
    io::{Read, Write},
    net::TcpListener,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// A server answering one connection with each of `responses` in turn, or
/// giving up after ten seconds. Joining it gives each raw request.
pub fn fake(responses: Vec<String>) -> (String, JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let thread = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut requests = Vec::new();
        for response in responses {
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
                    Err(_) => return requests,
                }
            };
            stream.set_nonblocking(false).unwrap();
            requests.push(read_request(&mut stream));
            let _ = stream.write_all(response.as_bytes());
        }
        requests
    });
    (endpoint, thread)
}

/// Read a request with a `Content-Length` body, returning it as text.
fn read_request(stream: &mut impl Read) -> String {
    let mut request = Vec::new();
    let mut buffer = [0; 4096];
    let mut expected = None;
    loop {
        let read = stream.read(&mut buffer).unwrap();
        assert_ne!(read, 0, "the request ended early");
        request.extend_from_slice(&buffer[..read]);
        if expected.is_none()
            && let Some(end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n")
        {
            let head = str::from_utf8(&request[..end]).unwrap();
            let length = head
                .lines()
                .filter_map(|line| line.split_once(": "))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .map_or(0, |(_, value)| value.parse::<usize>().unwrap());
            expected = Some(end + 4 + length);
        }
        if expected.is_some_and(|length| request.len() >= length) {
            return String::from_utf8_lossy(&request).into_owned();
        }
    }
}

/// A response with `status`, extra `headers` lines, and `body`, closing the
/// connection.
pub fn response(status: &str, headers: &[&str], body: &str) -> String {
    let mut head = format!("HTTP/1.1 {status}\r\n");
    for header in headers {
        head.push_str(header);
        head.push_str("\r\n");
    }
    let length = body.len();
    format!("{head}Content-Length: {length}\r\nConnection: close\r\n\r\n{body}")
}

/// The value of header `name` in a raw request, if present.
#[allow(dead_code)]
pub fn header<'a>(request: &'a str, name: &str) -> Option<&'a str> {
    let head = request.split("\r\n\r\n").next()?;
    head.lines()
        .skip(1)
        .filter_map(|line| line.split_once(": "))
        .find(|(header, _)| header.eq_ignore_ascii_case(name))
        .map(|(_, value)| value)
}

/// The names signed in a raw request's `Authorization` header.
#[allow(dead_code)]
pub fn signed_headers(request: &str) -> &str {
    let authorization = header(request, "authorization").expect("signed request");
    let start = authorization.find("SignedHeaders=").unwrap() + "SignedHeaders=".len();
    authorization[start..].split(',').next().unwrap()
}
