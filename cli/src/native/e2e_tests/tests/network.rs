use std::sync::{Arc, Mutex};
use tokio::io::AsyncWriteExt;

use super::{http_response, read_http_request};

mod download;
mod headers;
mod offline;
mod policy;

/// A fixture site that records every request path it answers and serves a
/// click-to-download page plus a valid one-page PDF.
struct E2eFixtureSite {
    origin: String,
    hits: Arc<Mutex<Vec<String>>>,
    server: tokio::task::JoinHandle<()>,
}

impl E2eFixtureSite {
    fn hits(&self, path: &str) -> usize {
        self.hits
            .lock()
            .unwrap()
            .iter()
            .filter(|recorded| recorded.as_str() == path)
            .count()
    }
}

/// A minimal one-page PDF with a valid cross-reference table.
fn e2e_pdf_bytes() -> Vec<u8> {
    let content = b"BT /F1 24 Tf 40 100 Td (Hello PDF) Tj ET\n";
    let mut stream = format!("<< /Length {} >>\nstream\n", content.len()).into_bytes();
    stream.extend_from_slice(content);
    stream.extend_from_slice(b"endstream");
    let objects = [
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 240 200] /Contents 4 0 R \
          /Resources << /Font << /F1 5 0 R >> >> >>"
            .to_vec(),
        stream,
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
    ];

    let mut pdf = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (index, object) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n", index + 1).as_bytes());
        pdf.extend_from_slice(object);
        pdf.extend_from_slice(b"\nendobj\n");
    }
    let xref = pdf.len();
    pdf.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
    pdf.extend_from_slice(b"0000000000 65535 f \n");
    for offset in offsets {
        pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
            objects.len() + 1,
            xref
        )
        .as_bytes(),
    );
    pdf
}

async fn e2e_fixture_site() -> E2eFixtureSite {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let hits = Arc::new(Mutex::new(Vec::<String>::new()));
    let recorded = hits.clone();
    let html = concat!(
        "<!doctype html><title>fixture</title>",
        "<a id=\"d\" href=\"/file.txt\" download=\"file.txt\">get</a>",
        "<a id=\"p\" href=\"/cat.pdf\">pdf</a>",
        "<a id=\"u\" href=\"/unmocked.txt\" download=\"unmocked.txt\">other</a>",
        "<button id=\"o\">open</button>",
        "<span id=\"s\">idle</span>",
        "<script>",
        "document.getElementById('d').addEventListener('click', function () {",
        "  fetch('/ping').then(function () {",
        "    document.getElementById('s').textContent = 'online';",
        "  }, function () {",
        "    document.getElementById('s').textContent = 'fetch failed';",
        "  });",
        "});",
        // A page the agent opens from script: it is a tab of its own, and it
        // needs its own offline state (#2882).
        "document.getElementById('o').addEventListener('click', function () {",
        "  window.open('about:blank');",
        "});",
        "</script>"
    )
    .to_string();
    let pdf = e2e_pdf_bytes();
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let recorded = recorded.clone();
            let html = html.clone();
            let pdf = pdf.clone();
            tokio::spawn(async move {
                let request = read_http_request(&mut stream).await;
                let Some(path) = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .map(str::to_string)
                else {
                    return;
                };
                recorded.lock().unwrap().push(path.clone());
                let response: Vec<u8> = if path == "/" || path == "/index.html" {
                    http_response("200 OK", "Content-Type: text/html\r\n", &html).into_bytes()
                } else if path == "/cat.pdf" {
                    let mut head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n",
                        pdf.len()
                    )
                    .into_bytes();
                    head.extend_from_slice(&pdf);
                    head
                } else if path == "/file.txt" {
                    http_response("200 OK", "Content-Type: text/plain\r\n", "secret-bytes\n")
                        .into_bytes()
                } else if path == "/unmocked.txt" {
                    http_response("200 OK", "Content-Type: text/plain\r\n", "unmocked-bytes\n")
                        .into_bytes()
                } else if path == "/popup.html" {
                    http_response(
                        "200 OK",
                        "Content-Type: text/html\r\n",
                        "<!doctype html><title>popup</title>\
                         <a id=\"d\" href=\"/file.txt\" download=\"file.txt\">get</a>",
                    )
                    .into_bytes()
                } else if path == "/ping" {
                    http_response("200 OK", "Content-Type: text/plain\r\n", "pong").into_bytes()
                } else {
                    http_response("404 Not Found", "Content-Type: text/plain\r\n", "missing")
                        .into_bytes()
                };
                let _ = stream.write_all(&response).await;
            });
        }
    });
    E2eFixtureSite {
        origin,
        hits,
        server,
    }
}
