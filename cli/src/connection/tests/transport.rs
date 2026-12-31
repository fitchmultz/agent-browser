use super::super::*;
use std::io::{Cursor, ErrorKind};

socket_test! {
    /// Regression for #2032: after a lost response, only reads can be replayed.
    #[cfg(unix)]
    fn lost_responses_retry_reads_but_never_mutations() {
        use std::os::unix::net::UnixListener;

        let session = "lost-reply";
        let path = get_socket_path(session);
        let listener = UnixListener::bind(&path).unwrap();
        let daemon = thread::spawn(move || {
            let mut requests = Vec::new();
            let mut url_attempts = 0;
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let mut line = String::new();
                if BufReader::new(&stream).read_line(&mut line).unwrap() == 0 {
                    // A connection without a request stops the fixture.
                    break;
                }
                let request: Value = serde_json::from_str(&line).unwrap();
                if request["action"] == "url" {
                    url_attempts += 1;
                    if url_attempts > 1 {
                        stream
                            .write_all(b"{\"success\":true,\"data\":{\"url\":\"https://example.com/\"}}\n")
                            .unwrap();
                    }
                }
                requests.push(request);
            }
            requests
        });

        let click = json!({"id": "1", "action": "click", "selector": "#go"});
        let url = json!({"id": "2", "action": "url"});
        let click_result = send_command(click.clone(), session);
        let url_result = send_command(url.clone(), session);
        // Signal EOF but keep the peer alive until accept finishes. On macOS,
        // setting a socket timeout after the peer disconnects returns EINVAL.
        let stop = UnixStream::connect(path).unwrap();
        stop.shutdown(std::net::Shutdown::Write).unwrap();
        assert_eq!(daemon.join().unwrap(), [click, url.clone(), url]);

        let click_response = click_result.expect("outcome_unknown is a failed response, not a send error");
        assert!(!click_response.success);
        assert_eq!(click_response.code.as_deref(), Some("outcome_unknown"));
        assert!(!daemon_unreachable(click_response.error.as_deref().unwrap()));

        let url_response = url_result.expect("a read can be retried after a lost response");
        assert!(url_response.success);
        assert_eq!(url_response.data, Some(json!({"url": "https://example.com/"})));
    }
}

// A small request normally fits in a socket write. Control how many bytes
// the transport accepts to exercise the otherwise nondeterministic boundary.
struct LimitedStream<'a> {
    remaining: usize,
    response: Cursor<&'a [u8]>,
}

impl Read for LimitedStream<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.response.read(buf)
    }
}

impl Write for LimitedStream<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = buf.len().min(self.remaining);
        if n == 0 {
            return Err(ErrorKind::WouldBlock.into());
        }
        self.remaining -= n;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn exchange_classifies_failures_by_whether_bytes_were_written() {
    for (case, remaining, response, not_sent) in [
        ("blocked", 0, "", true),
        ("partial write", 1, "", false),
        ("no response", 3, "", false),
        ("invalid response", 3, "garbage\n", false),
    ] {
        let stream = LimitedStream {
            remaining,
            response: Cursor::new(response.as_bytes()),
        };
        assert!(
            matches!(
                (exchange(stream, b"{}\n"), not_sent),
                (Err(SendError::NotSent(_)), true) | (Err(SendError::OutcomeUnknown(_)), false)
            ),
            "{case}"
        );
    }
}

#[test]
fn mutation_retries_only_transient_failures_before_any_bytes_are_written() {
    let mut attempts = 0;
    let result = send_with_retry(false, || {
        attempts += 1;
        if attempts == 1 {
            Err(SendError::NotSent("operation WouldBlock".to_owned()))
        } else {
            Ok(Response {
                success: true,
                ..Response::default()
            })
        }
    });
    assert!(result.unwrap().success);
    assert_eq!(attempts, 2);

    let mut attempts = 0;
    let result = send_with_retry(false, || {
        attempts += 1;
        Err(SendError::NotSent(
            "Failed to connect: Connection refused (os error 111)".to_owned(),
        ))
    });
    assert!(daemon_unreachable(&result.err().unwrap()));
    assert_eq!(attempts, 1);
}

#[test]
fn only_listed_actions_count_as_read_only() {
    assert!(is_read_only(&json!({"action": "snapshot"})));
    for request in [
        json!({"action": "click"}),
        json!({"action": "evaluate"}),
        json!({"action": "some_future_action"}),
        json!({}),
    ] {
        assert!(!is_read_only(&request), "{request}");
    }
}

#[test]
fn transport_distinguishes_retryable_errors_from_an_unreachable_daemon() {
    // Each numeric error has a neutral prefix so matching the plain-language
    // reason cannot mask a regression in the exact OS-code check.
    for (error, transient, unreachable) in [
        ("read failed (os error 35)", true, false),
        ("read failed (os error 11)", true, false),
        ("read failed (os error 54)", true, false),
        ("read failed (os error 104)", true, false),
        ("open failed (os error 2)", false, true),
        ("open failed (os error 61)", false, true),
        ("open failed (os error 111)", false, true),
        ("Failed to connect: socket unavailable", false, true),
        ("operation WouldBlock", true, false),
        ("Resource temporarily unavailable", true, false),
        ("Invalid response: EOF while parsing a value", true, false),
        (
            "Invalid response: expected value at line 1 column 0",
            true,
            false,
        ),
        ("Connection reset by peer", true, false),
        ("Broken pipe", true, false),
        ("Invalid JSON syntax", false, false),
        ("Permission denied", false, false),
    ] {
        assert_eq!(is_transient_error(error), transient, "{error}");
        assert_eq!(daemon_unreachable(error), unreachable, "{error}");
    }
}
