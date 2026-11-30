//! SMS catcher: the SMS version of Mailpit. A small HTTP server on 127.0.0.1 that pretends to be an
//! SMS gateway. Point a project's SMS API URL at it and every message is kept in an inbox inside
//! JOJO Server instead of going to a real phone.
//!
//! It understands:
//! - Twilio:   POST /2010-04-01/Accounts/{sid}/Messages.json  (To, From, Body)
//! - Vonage:   POST /sms/json                                  (to, from, text)
//! - anything else: GET or POST with the usual field names (to/number/msisdn/phone/mobile...,
//!   message/msg/text/body/sms..., from/sender/sender_id...), as a query string, a form or JSON.
//!   That covers most local gateways (BulkSMSBD, SSL Wireless, Infobip, MSG91 and similar).

use crate::manager::{e2s, load_settings, log, root, Emit};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const DEFAULT_PORT: u16 = 8026;
const KEEP: usize = 500;
const MAX_BODY: usize = 1024 * 1024;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Sms {
    pub id: String,
    /// Unix time in milliseconds.
    pub time: u64,
    pub to: String,
    pub from: String,
    pub body: String,
    /// "twilio", "vonage" or "http".
    pub api: String,
    pub method: String,
    pub path: String,
    /// Every field the app sent, as text.
    pub fields: Vec<(String, String)>,
}

pub fn port() -> u16 {
    load_settings().sms_port.filter(|p| *p >= 1024).unwrap_or(DEFAULT_PORT)
}

fn store() -> PathBuf {
    root().join("data").join("sms").join("messages.json")
}

static LOCK: Mutex<()> = Mutex::new(());
static SEQ: AtomicU64 = AtomicU64::new(0);

pub fn list() -> Vec<Sms> {
    let _g = LOCK.lock().unwrap();
    read_all()
}

fn read_all() -> Vec<Sms> {
    fs::read_to_string(store()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn write_all(v: &[Sms]) -> Result<(), String> {
    let p = store();
    fs::create_dir_all(p.parent().unwrap()).map_err(e2s)?;
    let tmp = p.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec(v).map_err(e2s)?).map_err(e2s)?;
    fs::rename(&tmp, &p).map_err(e2s)
}

fn add(m: Sms) -> Result<(), String> {
    let _g = LOCK.lock().unwrap();
    let mut v = read_all();
    v.insert(0, m);
    v.truncate(KEEP);
    write_all(&v)
}

pub fn delete(id: &str) -> Result<(), String> {
    let _g = LOCK.lock().unwrap();
    let mut v = read_all();
    v.retain(|m| m.id != id);
    write_all(&v)
}

pub fn clear() -> Result<(), String> {
    let _g = LOCK.lock().unwrap();
    write_all(&[])
}

// ------------------------------------------------------------------ server

pub struct SmsHandle {
    stop: Arc<AtomicBool>,
    pub port: u16,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl SmsHandle {
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

pub fn start(port: u16, emit: Emit) -> Result<SmsHandle, String> {
    let listener = TcpListener::bind(("127.0.0.1", port)).map_err(|e| {
        format!("Could not open port {port} for the SMS catcher: {e}. Pick another port in Settings.")
    })?;
    listener.set_nonblocking(true).map_err(e2s)?;
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let thread = std::thread::spawn(move || {
        while !flag.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let emit = emit.clone();
                    std::thread::spawn(move || {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                        if let Err(e) = handle(stream, port, &emit) {
                            log(&emit, "sms", "warn", format!("SMS catcher: {e}"));
                        }
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(100)),
                Err(_) => std::thread::sleep(Duration::from_millis(200)),
            }
        }
    });
    Ok(SmsHandle { stop, port, thread: Some(thread) })
}

struct Request {
    method: String,
    path: String,
    query: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

fn read_request(stream: &mut TcpStream) -> Result<Request, String> {
    let mut r = BufReader::new(stream.try_clone().map_err(e2s)?);
    let mut line = String::new();
    r.read_line(&mut line).map_err(e2s)?;
    let mut parts = line.split_whitespace();
    let method = parts.next().ok_or("empty request")?.to_uppercase();
    let target = parts.next().ok_or("no path")?.to_string();
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target, String::new()),
    };
    let mut headers = vec![];
    loop {
        let mut h = String::new();
        if r.read_line(&mut h).map_err(e2s)? == 0 {
            break;
        }
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
        if headers.len() > 100 {
            return Err("too many headers".into());
        }
    }
    let mut req = Request { method, path, query, headers, body: vec![] };
    if req.header("Expect").map(|v| v.eq_ignore_ascii_case("100-continue")).unwrap_or(false) {
        stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").map_err(e2s)?;
    }
    let chunked = req.header("Transfer-Encoding").map(|v| v.to_ascii_lowercase().contains("chunked")).unwrap_or(false);
    if chunked {
        loop {
            let mut size = String::new();
            r.read_line(&mut size).map_err(e2s)?;
            let n = usize::from_str_radix(size.trim().split(';').next().unwrap_or("0"), 16).map_err(e2s)?;
            if n == 0 || req.body.len() + n > MAX_BODY {
                break;
            }
            let mut chunk = vec![0u8; n + 2];
            r.read_exact(&mut chunk).map_err(e2s)?;
            req.body.extend_from_slice(&chunk[..n]);
        }
    } else if let Some(len) = req.header("Content-Length").and_then(|v| v.parse::<usize>().ok()) {
        if len > MAX_BODY {
            return Err("request body too large".into());
        }
        let mut body = vec![0u8; len];
        r.read_exact(&mut body).map_err(e2s)?;
        req.body = body;
    }
    Ok(req)
}

fn respond(stream: &mut TcpStream, status: &str, ctype: &str, body: &str) -> Result<(), String> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).map_err(e2s)?;
    stream.write_all(body.as_bytes()).map_err(e2s)?;
    stream.flush().map_err(e2s)
}

/// All fields of a request: query string, then a form or JSON body. JSON is flattened, so
/// `{"messages":[{"to":"1"}]}` gives `messages.0.to = 1`.
fn fields_of(req: &Request) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> =
        url::form_urlencoded::parse(req.query.as_bytes()).map(|(k, v)| (k.to_string(), v.to_string())).collect();
    let text = String::from_utf8_lossy(&req.body).to_string();
    let t = text.trim();
    if t.starts_with('{') || t.starts_with('[') {
        if let Ok(v) = serde_json::from_str::<Value>(t) {
            flatten("", &v, &mut out);
            return out;
        }
    }
    if !t.is_empty() {
        out.extend(url::form_urlencoded::parse(t.as_bytes()).map(|(k, v)| (k.to_string(), v.to_string())));
    }
    out
}

fn flatten(prefix: &str, v: &Value, out: &mut Vec<(String, String)>) {
    let key = |k: &str| if prefix.is_empty() { k.to_string() } else { format!("{prefix}.{k}") };
    match v {
        Value::Object(m) => m.iter().for_each(|(k, v)| flatten(&key(k), v, out)),
        Value::Array(a) => a.iter().enumerate().for_each(|(i, v)| flatten(&key(&i.to_string()), v, out)),
        Value::String(s) => out.push((prefix.to_string(), s.clone())),
        Value::Null => {}
        other => out.push((prefix.to_string(), other.to_string())),
    }
}

const TO_KEYS: &[&str] = &[
    "to", "number", "numbers", "msisdn", "phone", "phone_number", "phonenumber", "mobile", "mobile_number", "mobiles",
    "recipient", "recipients", "receiver", "contacts", "contact", "destination", "destinations", "dest", "cell",
];
const BODY_KEYS: &[&str] = &["body", "message", "msg", "text", "sms", "content", "sms_text", "smstext", "message_body", "messagebody"];
const FROM_KEYS: &[&str] = &["from", "sender", "sender_id", "senderid", "source", "originator", "mask", "masking"];

/// The value of the first field whose last name part (after the last dot, ignoring an
/// index) is one of `keys`. Several matches for "to" are joined with commas.
fn pick(fields: &[(String, String)], keys: &[&str], join: bool) -> String {
    let name_of = |k: &str| {
        let mut parts: Vec<&str> = k.split('.').filter(|p| p.parse::<usize>().is_err()).collect();
        parts.pop().unwrap_or("").trim_end_matches("[]").to_ascii_lowercase()
    };
    for want in keys {
        let found: Vec<&str> =
            fields.iter().filter(|(k, v)| name_of(k) == *want && !v.trim().is_empty()).map(|(_, v)| v.as_str()).collect();
        if !found.is_empty() {
            return if join { found.join(", ") } else { found[0].to_string() };
        }
    }
    String::new()
}

fn new_id() -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    format!("{:x}{:04x}", now.as_millis(), SEQ.fetch_add(1, Ordering::SeqCst) & 0xffff)
}

fn handle(mut stream: TcpStream, port: u16, emit: &Emit) -> Result<(), String> {
    let req = read_request(&mut stream)?;
    if req.method == "OPTIONS" {
        return respond(&mut stream, "204 No Content", "text/plain", "");
    }
    let fields = fields_of(&req);
    let path_l = req.path.to_ascii_lowercase();
    let api = if path_l.contains("/accounts/") && path_l.ends_with("/messages.json") {
        "twilio"
    } else if path_l.ends_with("/sms/json") {
        "vonage"
    } else {
        "http"
    };
    let to = pick(&fields, TO_KEYS, true);
    let body = pick(&fields, BODY_KEYS, false);
    if fields.is_empty() || (to.is_empty() && body.is_empty() && api == "http") {
        // A browser or a health check: say what this is.
        if req.method == "GET" {
            let page = format!(
                "<!doctype html><meta charset=utf-8><title>JOJO SMS catcher</title><body style=\"font-family:sans-serif;padding:24px\">\
                 <h2>JOJO Server SMS catcher</h2><p>Send SMS here instead of to a real gateway, for example:</p>\
                 <pre>POST http://127.0.0.1:{port}/send\nto=01700000000&amp;message=Hello</pre>\
                 <p>Messages appear in JOJO Server &rarr; SMS.</p></body>"
            );
            return respond(&mut stream, "200 OK", "text/html; charset=utf-8", &page);
        }
        return respond(&mut stream, "400 Bad Request", "application/json", r#"{"status":"error","error":"No phone number or message found in the request"}"#);
    }
    let m = Sms {
        id: new_id(),
        time: SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64,
        to: to.clone(),
        from: pick(&fields, FROM_KEYS, false),
        body: body.clone(),
        api: api.to_string(),
        method: req.method.clone(),
        path: req.path.clone(),
        fields,
    };
    add(m.clone())?;
    emit("sms", json!(m));
    log(emit, "sms", "info", format!("SMS to {}: {}", if to.is_empty() { "?" } else { &to }, body.chars().take(60).collect::<String>()));

    let reply = match api {
        "twilio" => (
            "201 Created",
            json!({
                "sid": format!("SM{}", m.id), "status": "queued", "to": m.to, "from": m.from, "body": m.body,
                "num_segments": "1", "direction": "outbound-api", "price": null, "error_code": null, "error_message": null,
                "account_sid": req.path.split('/').nth(3).unwrap_or(""), "uri": req.path,
            }),
        ),
        "vonage" => (
            "200 OK",
            json!({ "message-count": "1", "messages": [{
                "to": m.to, "message-id": m.id, "status": "0", "remaining-balance": "100.00", "message-price": "0.00", "network": "00000"
            }]}),
        ),
        _ => (
            "200 OK",
            json!({ "status": "success", "success": true, "response_code": 202, "code": 200, "message_id": m.id, "id": m.id,
                    "message": "SMS caught by JOJO Server" }),
        ),
    };
    respond(&mut stream, reply.0, "application/json", &reply.1.to_string())
}

/// Send one message to the running catcher, the way an app would (used by the "Send test SMS" button).
pub fn send_test(port: u16) -> Result<(), String> {
    ureq::post(&format!("http://127.0.0.1:{port}/send"))
        .timeout(Duration::from_secs(5))
        .send_form(&[("to", "01700000000"), ("from", "JOJO"), ("message", "Hello from JOJO Server! Your code is 123456.")])
        .map_err(|e| format!("The SMS catcher did not answer: {e}"))?;
    Ok(())
}

// ------------------------------------------------------------------ Core integration

impl crate::manager::Core {
    /// Start the SMS catcher (it runs whenever JOJO Server is open). Does nothing if it already runs.
    pub fn sms_start(&self) -> Result<(), String> {
        let mut g = self.sms.lock().unwrap();
        if g.is_some() {
            return Ok(());
        }
        let p = port();
        *g = Some(start(p, self.emit().clone())?);
        log(self.emit(), "sms", "ok", format!("SMS catcher listening on http://127.0.0.1:{p}"));
        Ok(())
    }

    pub fn sms_stop(&self) {
        if let Some(h) = self.sms.lock().unwrap().take() {
            h.stop();
        }
    }

    /// Move the catcher to another port (it restarts right away).
    pub fn set_sms_port(&self, p: u16) -> Result<(), String> {
        if p < 1024 {
            return Err("Use a port between 1024 and 65535.".into());
        }
        let mut s = crate::manager::load_settings();
        let old = s.sms_port;
        s.sms_port = Some(p);
        crate::manager::save_settings(&s)?;
        self.sms_stop();
        if let Err(e) = self.sms_start() {
            // Go back to the port that worked.
            s.sms_port = old;
            crate::manager::save_settings(&s)?;
            let _ = self.sms_start();
            return Err(e);
        }
        Ok(())
    }

    pub fn sms_test(&self) -> Result<(), String> {
        self.sms_start()?;
        let p = self.sms.lock().unwrap().as_ref().map(|h| h.port).unwrap_or_else(port);
        send_test(p)
    }
}
