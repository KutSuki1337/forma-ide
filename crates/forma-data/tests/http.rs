use forma_data::local_http::{get_local, HttpError, Limits, Media};
use serde_json::json;
use std::future::{pending, Future};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::thread;
use std::time::Duration;

fn serve(f: impl FnOnce(TcpStream) + Send + 'static) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/api?q=fixture", listener.local_addr().unwrap());
    let task = thread::spawn(move || {
        let (mut client, _) = listener.accept().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut reader = BufReader::new(&mut client);
        let mut request = String::new();
        loop {
            let mut line = String::new();
            assert!(reader.read_line(&mut line).unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            request.push_str(&line);
        }
        assert!(request.starts_with("GET /api?q=fixture HTTP/1.1\r\n"));
        let lower = request.to_ascii_lowercase();
        assert!(!lower.contains("authorization:"));
        assert!(!lower.contains("cookie:"));
        f(client);
    });
    (url, task)
}
fn run<T>(future: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

#[test]
fn chunked_json_is_real_and_known_credentials_are_redacted() {
    let raw = br#"{"label":"ok","nested":[{"X-API-Key":"SENTINEL","refreshToken":"SENTINEL","uri":"http://127.0.0.1/a?code=SENTINEL","plain":"Bearer SENTINEL"}],"n":17}"#;
    let (url, server) = serve(move |mut io| {
        io.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/problem+json; charset=UTF-8\r\nSet-Cookie: token=SENTINEL\r\nTransfer-Encoding: chunked\r\n\r\n").unwrap();
        for chunk in raw.chunks(9) {
            write!(io, "{:x}\r\n", chunk.len()).unwrap();
            io.write_all(chunk).unwrap();
            io.write_all(b"\r\n").unwrap();
        }
        io.write_all(b"0\r\n\r\n").unwrap();
    });
    let result = run(get_local(&url, Limits::default(), pending())).unwrap();
    server.join().unwrap();
    let summary = result.summary();
    assert_eq!(
        (summary.status, summary.body_bytes, summary.media),
        (200, raw.len(), Media::Json)
    );
    let actual = result.redacted_json().unwrap();
    assert_eq!(actual["label"], "ok");
    assert_eq!(actual["n"], 17);
    assert_eq!(actual["nested"][0]["X-API-Key"], "[REDACTED]");
    assert!(!serde_json::to_string(&actual).unwrap().contains("SENTINEL"));
    assert!(!format!("{result:?}").contains("SENTINEL"));
}

#[test]
fn active_cancel_and_deadline_close_an_incomplete_response_socket() {
    for cancel in [true, false] {
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
        let (url, server) = serve(move |mut io| {
            io.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10000\r\n\r\npartial")
                .unwrap();
            ready_tx.send(()).unwrap();
            let mut one = [0];
            match io.read(&mut one) {
                Ok(0) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
                    ) => {}
                other => panic!("connection was not closed on cancel/deadline: {other:?}"),
            }
            closed_tx.send(()).unwrap();
        });
        let sig = async move {
            ready_rx.await.unwrap();
            if !cancel {
                pending::<()>().await;
            }
        };
        let timeout_ms = if cancel { 5000 } else { 200 };
        let error = run(async {
            let error = get_local(
                &url,
                Limits {
                    timeout_ms,
                    ..Limits::default()
                },
                sig,
            )
            .await
            .unwrap_err();
            // Prove the socket closes while the runtime is still alive.
            tokio::time::timeout(Duration::from_secs(2), closed_rx)
                .await
                .unwrap()
                .unwrap();
            error
        });
        assert_eq!(
            error,
            if cancel {
                HttpError::Cancelled
            } else {
                HttpError::TimedOut
            }
        );
        server.join().unwrap();
    }
}

#[test]
fn body_cap_checks_known_and_chunked_lengths_and_catches_short_bodies() {
    for (response,expected) in [
        ("HTTP/1.1 200 OK\r\nContent-Length: 7\r\n\r\n1234567",HttpError::BodyTooLarge),
        ("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\n123\r\n3\r\n456\r\n0\r\n\r\n",HttpError::BodyTooLarge),
        ("HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n123",HttpError::Protocol),
    ] {
        let(url,server)=serve(move|mut io|io.write_all(response.as_bytes()).unwrap());
        let err=run(get_local(&url,Limits{max_bytes:5,..Limits::default()},pending())).unwrap_err();
        assert_eq!(err,expected);server.join().unwrap();
    }
}

#[test]
fn parameters_and_endpoints_fail_closed_without_sending() {
    // Build fictional authority components separately; no credential-form URI in source.
    let authority = ["fictional-user", "fictional-value"].join(":");
    let user_info_url = format!("http://{authority}{}127.0.0.1:8000/", char::from(64));
    for raw in [
        "https://127.0.0.1:8443/",
        "http://example.invalid:8000/",
        "http://192.0.2.1:8000/",
        user_info_url.as_str(),
        "http://127.0.0.1:8000/#frag",
        "http://127.0.0.1/",
        "http://127.0.0.1:0/",
    ] {
        assert_eq!(
            run(get_local(raw, Limits::default(), pending())).unwrap_err(),
            HttpError::BadEndpoint
        );
    }
    let model = Limits {
        timeout_ms: 0,
        ..Limits::default()
    };
    assert_eq!(
        run(get_local("http://[::1]:8000/", model, pending())).unwrap_err(),
        HttpError::BadLimits
    );
    assert_eq!(
        run(get_local("http://[::1]:8000/", Limits::default(), async {})).unwrap_err(),
        HttpError::Cancelled
    );
}

#[test]
fn metadata_only_response_does_not_follow_redirect_or_parse_text_as_json() {
    let (url, server) = serve(|mut io| {
        io.write_all(b"HTTP/1.1 302 Found\r\nLocation: /must-not-follow?token=SENTINEL\r\nContent-Type: text/plain\r\nContent-Length: 8\r\n\r\nSENTINEL").unwrap()
    });
    let result = run(get_local(&url, Limits::default(), pending())).unwrap();
    server.join().unwrap();
    assert_eq!(result.summary().status, 302);
    assert_eq!(result.summary().media, Media::Text);
    assert_eq!(result.redacted_json().unwrap_err(), HttpError::NotJson);
    assert!(!format!("{result:?}").contains("SENTINEL"));
    let (url, s) = serve(|mut io| {
        io.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 4\r\n\r\nnull",
        )
        .unwrap()
    });
    assert_eq!(
        run(get_local(&url, Limits::default(), pending()))
            .unwrap()
            .redacted_json()
            .unwrap(),
        json!(null)
    );
    s.join().unwrap();
}
