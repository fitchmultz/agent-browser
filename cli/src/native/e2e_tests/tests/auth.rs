use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

mod login;
mod origin;

/// Starts a tiny HTTP server that serves a delayed-render login form.
///
/// The page continuously fetches `/ping` so `networkidle` is hard to reach,
/// while the login form itself appears after `render_delay_ms`.
async fn start_delayed_login_server(
    render_delay_ms: u64,
    ping_interval_ms: u64,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base_url = format!("http://127.0.0.1:{}", port);

    let handle = tokio::spawn(async move {
        // Serve enough requests for navigation + many background /ping calls.
        for _ in 0..1000 {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };

            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]);
                let request_line = request.lines().next().unwrap_or_default();
                let path = request_line.split_whitespace().nth(1).unwrap_or("/");

                let (status, content_type, body) = if path.starts_with("/ping") {
                    ("204 No Content", "text/plain", String::new())
                } else {
                    let html = format!(
                        r#"<!doctype html>
<html>
  <head><meta charset="utf-8"><title>Delayed Login</title></head>
  <body>
    <input id="search" type="text" name="search" />
    <div id="root">loading...</div>
    <script>
      setInterval(() => {{
        fetch('/ping?ts=' + Date.now()).catch(() => {{}});
      }}, {ping_interval_ms});

      setTimeout(() => {{
        const root = document.getElementById('root');
        root.innerHTML = `
          <form id="login-form">
            <input type="email" name="email" />
            <input type="password" name="password" />
            <button type="submit">Sign in</button>
          </form>
        `;
        document.getElementById('login-form').addEventListener('submit', function(e) {{
          e.preventDefault();
          e.stopPropagation();
          window.__submitted = true;
        }});
      }}, {render_delay_ms});
    </script>
  </body>
</html>"#,
                    );
                    ("200 OK", "text/html", html)
                };

                let response = format!(
                    "HTTP/1.1 {}\r\nContent-Type: {}\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    status,
                    content_type,
                    body.len(),
                    body,
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.flush().await;
            });
        }
    });

    (base_url, handle)
}

/// Starts a stateful login page whose form appears only after an in-page
/// action. The counter covers top-level documents so tests can prove that
/// no-navigation login did not reload or replace the page.
async fn start_stateful_auth_login_server(
) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base_url = format!("http://127.0.0.1:{}", port);
    let document_requests = Arc::new(AtomicUsize::new(0));
    let counter = document_requests.clone();

    let handle = tokio::spawn(async move {
        for _ in 0..100 {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let counter = counter.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]);
                let path = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");
                if !path.starts_with("/favicon") {
                    counter.fetch_add(1, Ordering::SeqCst);
                }

                let body = r#"<!doctype html>
<html>
  <head><meta charset="utf-8"><title>Stateful Login</title><link rel="icon" href="data:," /></head>
  <body>
    <button id="reveal" type="button">Continue to login</button>
    <form id="login-form" style="display:none">
      <input type="email" name="email" />
      <input type="password" name="password" />
      <button type="submit">Sign in</button>
    </form>
    <script>
      document.getElementById('reveal').addEventListener('click', () => {
        document.getElementById('login-form').style.display = 'block';
        window.__revealed = true;
      });
      document.getElementById('login-form').addEventListener('submit', (event) => {
        event.preventDefault();
        window.__submitted = true;
      });
    </script>
  </body>
</html>"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body,
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.flush().await;
            });
        }
    });

    (base_url, document_requests, handle)
}

/// Serves the pages used by the navigation origin guard test: a login form, a
/// cross-origin redirect to another fixture server, a page that replaces its
/// own document before its login form exists, same-origin replacements that
/// render the login form on load or after the username fill starts, and a blank
/// page.
async fn start_auth_login_origin_guard_server(
    redirect_target: Option<String>,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base_url = format!("http://127.0.0.1:{}", port);
    let server_base = base_url.clone();

    let handle = tokio::spawn(async move {
        for _ in 0..200 {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let redirect_target = redirect_target.clone();
            let self_base = server_base.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]);
                let path = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");

                let mut extra_header = String::new();
                let (status, body) = if path.starts_with("/redirect") {
                    let target = redirect_target.unwrap_or_default();
                    extra_header = format!("Location: {target}/attacker?expected={self_base}\r\n");
                    ("302 Found", String::new())
                } else if path.starts_with("/reload-on-user") && !path.contains("again=1") {
                    (
                        "200 OK",
                        r#"<!doctype html>
<html>
  <head><meta charset="utf-8"><title>Replacing login</title><link rel="icon" href="data:," /></head>
  <body>
    <main>Loading login</main>
    <script>
      setTimeout(() => { location.replace('/reload-on-user?again=1'); }, 1500);
    </script>
  </body>
</html>"#
                            .to_string(),
                    )
                } else if path.starts_with("/disabled-submit") {
                    (
                        "200 OK",
                        auth_login_origin_guard_form_with_button(
                            r#"<button type="submit" disabled>Sign in</button>"#,
                        ),
                    )
                } else if path.starts_with("/aria-disabled-submit") {
                    (
                        "200 OK",
                        auth_login_origin_guard_form_with_button(
                            r#"<button type="submit" aria-disabled="true">Sign in</button>"#,
                        ),
                    )
                } else if path.starts_with("/disable-on-blur") {
                    (
                        "200 OK",
                        r#"<!doctype html>
<html>
  <head><meta charset="utf-8"><title>Disable on blur login</title><link rel="icon" href="data:," /></head>
  <body>
    <form id="login-form">
      <input type="email" name="email" autocomplete="username" />
      <input type="password" name="password" autocomplete="current-password" />
      <button id="submit" type="submit">Sign in</button>
    </form>
    <script>
      window.__disabledOnBlur = false;
      window.__submitted = false;
      const submit = document.getElementById('submit');
      document.querySelector('input[type=password]').addEventListener('blur', () => {
        submit.disabled = true;
        window.__disabledOnBlur = true;
      });
      document.getElementById('login-form').addEventListener('submit', (event) => {
        event.preventDefault();
        window.__submitted = true;
      });
    </script>
  </body>
</html>"#
                            .to_string(),
                    )
                } else if path.starts_with("/blur-commit") {
                    (
                        "200 OK",
                        r#"<!doctype html>
<html>
  <head><meta charset="utf-8"><title>Blur commit login</title><link rel="icon" href="data:," /></head>
  <body>
    <form id="login-form">
      <input type="email" name="email" autocomplete="username" />
      <input type="password" name="password" autocomplete="current-password" />
      <button type="submit">Sign in</button>
    </form>
    <script>
      window.__committedUser = '';
      window.__committedPass = '';
      window.__passwordBlurred = false;
      window.__submitted = false;
      window.__submittedPass = '';
      const email = document.querySelector('input[type=email]');
      const pass = document.querySelector('input[type=password]');
      email.addEventListener('blur', () => { window.__committedUser = email.value; });
      pass.addEventListener('blur', () => {
        window.__passwordBlurred = true;
        window.__committedPass = pass.value;
      });
      pass.addEventListener('change', () => { window.__committedPass = pass.value; });
      document.getElementById('login-form').addEventListener('submit', (e) => {
        e.preventDefault();
        window.__submitted = true;
        window.__submittedPass = window.__committedPass;
      });
    </script>
  </body>
</html>"#
                            .to_string(),
                    )
                } else if path.starts_with("/replace-on-load") {
                    if path.contains("step=form") {
                        ("200 OK", auth_login_origin_guard_replacement_form("form"))
                    } else {
                        (
                            "200 OK",
                            r#"<!doctype html>
<html>
  <head><meta charset="utf-8"><title>Replacing login</title><link rel="icon" href="data:," /></head>
  <body>
    <main>Loading login</main>
    <script>
      window.addEventListener('load', () => {
        location.replace('/replace-on-load?step=form');
      });
    </script>
  </body>
</html>"#
                                .to_string(),
                        )
                    }
                } else if path.starts_with("/replace-on-fill") {
                    if path.contains("step=2") {
                        ("200 OK", auth_login_origin_guard_replacement_form("2"))
                    } else {
                        (
                            "200 OK",
                            auth_login_origin_guard_form().replacen(
                                "<script>",
                                r#"<script>
      document.querySelector('input[type=email]').addEventListener('input', () => {
        location.replace('/replace-on-fill?step=2');
      });"#,
                                1,
                            ),
                        )
                    }
                } else if path.starts_with("/blank") {
                    (
                        "200 OK",
                        "<!doctype html><title>Blank page</title>".to_string(),
                    )
                } else if path.starts_with("/attacker") {
                    ("200 OK", auth_login_origin_guard_spoofed_form())
                } else {
                    ("200 OK", auth_login_origin_guard_form().to_string())
                };

                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: text/html\r\n{extra_header}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len(),
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.flush().await;
            });
        }
    });

    (base_url, handle)
}

fn auth_login_origin_guard_form() -> &'static str {
    r#"<!doctype html>
<html>
  <head><meta charset="utf-8"><title>Origin guard login</title><link rel="icon" href="data:," /></head>
  <body>
    <form id="login-form">
      <input type="email" name="email" />
      <input type="password" name="password" />
      <button type="submit">Sign in</button>
    </form>
    <script>
      window.__filled = { user: false, pass: false };
      document.querySelector('input[type=email]').addEventListener('input', () => {
        window.__filled.user = true;
      });
      document.querySelector('input[type=password]').addEventListener('input', () => {
        window.__filled.pass = true;
      });
      document.getElementById('login-form').addEventListener('submit', (event) => {
        event.preventDefault();
        window.__submitted = true;
      });
    </script>
  </body>
</html>"#
}

/// The form variant used by the redirected attacker page. It overrides
/// `window.String` so a main-world origin read would report the expected
/// origin, proving the guard relies on the browser-reported security origin.
fn auth_login_origin_guard_spoofed_form() -> String {
    auth_login_origin_guard_form().replacen(
        "<script>",
        r#"<script>
      window.__expectedOrigin = new URLSearchParams(location.search).get('expected') || '';
      window.String = function () { return window.__expectedOrigin; };
      window.__stringSpoofed = true;"#,
        1,
    )
}

fn auth_login_origin_guard_form_with_button(button: &str) -> String {
    auth_login_origin_guard_form().replacen(r#"<button type="submit">Sign in</button>"#, button, 1)
}

/// The same login form, tagged with the step that rendered it, so a test can
/// tell the original document from the same-origin replacement.
fn auth_login_origin_guard_replacement_form(step: &str) -> String {
    auth_login_origin_guard_form().replacen(
        "<script>",
        &format!("<script>\n      window.__replacementStep = '{step}';"),
        1,
    )
}
