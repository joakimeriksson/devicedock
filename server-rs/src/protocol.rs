//! Wire protocol. The page checks the same rules in apps/web/src/protocol.js: keep the two in step. Used by the
//! backend and, inside the sandbox, by the bridge service, `device` and the MCP server.
//! Parsing rules: unknown keys on the outer request/message objects are dropped, strict objects (the args) reject
//! them, and defaults are filled in so what we forward to the browser is the normalised request.
use base64::alphabet::STANDARD;
use base64::engine::{general_purpose::GeneralPurpose, DecodePaddingMode, GeneralPurposeConfig};
use base64::Engine;
use serde_json::{json, Map, Value};

pub const MAX_AUTONOMY_MS: i64 = 2 * 60 * 60 * 1000;
pub const MAX_BYTES: usize = 16384;
pub const MAX_BUFFER: usize = 65536;
pub const MAX_PENDING: usize = 64;
pub const MAX_DAP_PACKET: usize = 1024;

const B64: GeneralPurpose = GeneralPurpose::new(
    &STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_allow_trailing_bits(true)
        .with_decode_padding_mode(DecodePaddingMode::RequireCanonical),
);

pub type R<T> = Result<T, String>;

pub fn is_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
}

/// Same rule as the zod `base64` schema: canonical padded base64, at most `max` decoded bytes.
pub fn decode_base64(s: &str, max: usize) -> R<Vec<u8>> {
    if s.len() > MAX_BYTES.div_ceil(3) * 4 {
        return Err("Payload too large".into());
    }
    let bytes = B64.decode(s).map_err(|_| "Invalid base64".to_string())?;
    if bytes.len() > max {
        return Err("Payload too large".into());
    }
    Ok(bytes)
}

pub fn encode_base64(b: &[u8]) -> String {
    B64.encode(b)
}

fn obj<'a>(v: &'a Value, what: &str) -> R<&'a Map<String, Value>> {
    v.as_object().ok_or_else(|| format!("{what}: expected an object"))
}
fn strict(m: &Map<String, Value>, allowed: &[&str], what: &str) -> R<()> {
    match m.keys().find(|k| !allowed.contains(&k.as_str())) {
        Some(k) => Err(format!("{what}: unrecognized key \"{k}\"")),
        None => Ok(()),
    }
}
/// zod `.int()`: any finite JSON number without a fractional part (5.0 counts), within the safe-integer range.
fn int(v: &Value) -> Option<i64> {
    let f = v.as_f64()?;
    (f.fract() == 0.0 && f.abs() <= 9_007_199_254_740_991.0).then_some(f as i64)
}
/// Present-and-valid, absent, or an error (null is not "absent" for zod `.optional()`).
fn opt<'a>(m: &'a Map<String, Value>, k: &str) -> Option<&'a Value> {
    m.get(k)
}
fn req_int(m: &Map<String, Value>, k: &str, lo: i64, hi: i64) -> R<i64> {
    let v = m.get(k).ok_or_else(|| format!("{k}: required"))?;
    int(v).filter(|n| *n >= lo && *n <= hi).ok_or_else(|| format!("{k}: expected an integer in {lo}..{hi}"))
}
fn opt_int(m: &Map<String, Value>, k: &str, lo: i64, hi: i64) -> R<Option<i64>> {
    match opt(m, k) {
        None => Ok(None),
        Some(_) => req_int(m, k, lo, hi).map(Some),
    }
}
fn opt_uuid(m: &Map<String, Value>, k: &str) -> R<Option<String>> {
    match opt(m, k) {
        None => Ok(None),
        Some(Value::String(s)) if is_uuid(s) => Ok(Some(s.clone())),
        Some(_) => Err(format!("{k}: invalid uuid")),
    }
}
fn req_uuid(m: &Map<String, Value>, k: &str) -> R<String> {
    opt_uuid(m, k)?.ok_or_else(|| format!("{k}: required"))
}
fn req_bool(m: &Map<String, Value>, k: &str) -> R<bool> {
    m.get(k).and_then(Value::as_bool).ok_or_else(|| format!("{k}: expected a boolean"))
}
fn opt_str(m: &Map<String, Value>, k: &str, min: usize, max: usize) -> R<Option<String>> {
    match opt(m, k) {
        None => Ok(None),
        // zod counts UTF-16 code units.
        Some(Value::String(s)) if (min..=max).contains(&s.encode_utf16().count()) => Ok(Some(s.clone())),
        Some(_) => Err(format!("{k}: expected a string of {min}..{max} characters")),
    }
}
fn enum_default(m: &Map<String, Value>, k: &str, allowed: &[&str], default: &str) -> R<Value> {
    match opt(m, k) {
        None => Ok(json!(default)),
        Some(Value::String(s)) if allowed.contains(&s.as_str()) => Ok(json!(s)),
        Some(_) => Err(format!("{k}: expected one of {allowed:?}")),
    }
}
fn lit_default(m: &Map<String, Value>, k: &str, allowed: &[i64], default: i64) -> R<Value> {
    match opt(m, k) {
        None => Ok(json!(default)),
        Some(v) => match v.as_i64().filter(|n| allowed.contains(n)) {
            Some(n) => Ok(json!(n)),
            None => Err(format!("{k}: expected one of {allowed:?}")),
        },
    }
}

pub const OPS: [&str; 14] = [
    "devices.list", "serial.acquire", "serial.release", "serial.connect", "serial.disconnect", "serial.configure",
    "serial.signals", "serial.write", "probe.open", "probe.close", "probe.transfer", "flash.open", "flash.close",
    "serial.read",
];
/// A new flash session waits this long for its first write, signal or line change (`idf.py flash` builds first)...
pub const FLASH_START_MS: i64 = 10 * 60 * 1000;
/// ...then ends after this long without one...
pub const FLASH_IDLE_MS: i64 = 2 * 60 * 1000;
/// ...and this long after it opened at the latest, however busy it is.
pub const FLASH_MAX_MS: i64 = 20 * 60 * 1000;
/// Operations a flash session covers: everything esptool does to a port, except closing it (that ends the share).
pub const FLASH_OPS: [&str; 4] = ["serial.write", "serial.signals", "serial.configure", "serial.connect"];

#[derive(Clone, Debug)]
pub struct Request {
    pub id: String,
    pub device_id: Option<String>,
    pub generation: Option<i64>,
    pub deadline: i64,
    pub lease: Option<String>,
    pub op: String,
    /// Normalised arguments (defaults filled in), forwarded to the page as is.
    pub args: Value,
}

impl Request {
    pub fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("v".into(), json!(1));
        m.insert("id".into(), json!(self.id));
        if let Some(d) = &self.device_id {
            m.insert("deviceId".into(), json!(d));
        }
        if let Some(g) = self.generation {
            m.insert("generation".into(), json!(g));
        }
        m.insert("deadline".into(), json!(self.deadline));
        if let Some(l) = &self.lease {
            m.insert("lease".into(), json!(l));
        }
        m.insert("op".into(), json!(self.op));
        m.insert("args".into(), self.args.clone());
        Value::Object(m)
    }
    pub fn arg_i64(&self, k: &str) -> Option<i64> {
        self.args.get(k).and_then(Value::as_i64)
    }
}

pub fn serial_options(a: &Map<String, Value>) -> R<Value> {
    strict(a, &["baudRate", "dataBits", "stopBits", "parity", "flowControl"], "args")?;
    Ok(json!({
        "baudRate": req_int(a, "baudRate", 300, 4_000_000)?,
        "dataBits": lit_default(a, "dataBits", &[7, 8], 8)?,
        "stopBits": lit_default(a, "stopBits", &[1, 2], 1)?,
        "parity": enum_default(a, "parity", &["none", "even", "odd"], "none")?,
        "flowControl": enum_default(a, "flowControl", &["none", "hardware"], "none")?,
    }))
}

fn parse_args(op: &str, v: &Value) -> R<Value> {
    let a = obj(v, "args")?;
    match op {
        "devices.list" | "serial.acquire" | "serial.release" | "serial.disconnect" | "probe.open" | "probe.close"
        | "flash.close" => {
            strict(a, &[], "args")?;
            Ok(json!({}))
        }
        "serial.connect" | "serial.configure" => serial_options(a),
        "flash.open" => {
            strict(a, &["purpose"], "args")?;
            Ok(match opt_str(a, "purpose", 0, 200)? {
                Some(p) => json!({ "purpose": p }),
                None => json!({}),
            })
        }
        "serial.signals" => {
            strict(a, &["dataTerminalReady", "requestToSend", "break"], "args")?;
            let mut out = Map::new();
            for k in ["dataTerminalReady", "requestToSend", "break"] {
                if let Some(x) = a.get(k) {
                    out.insert(k.into(), json!(x.as_bool().ok_or_else(|| format!("{k}: expected a boolean"))?));
                }
            }
            Ok(Value::Object(out))
        }
        "serial.write" | "probe.transfer" => {
            strict(a, &["data"], "args")?;
            let s = a.get("data").and_then(Value::as_str).ok_or("data: expected a string")?;
            let bytes = decode_base64(s, MAX_BYTES)?;
            if op == "probe.transfer" && (bytes.is_empty() || bytes.len() > MAX_DAP_PACKET) {
                return Err("DAP packet empty or larger than 1024 bytes".into());
            }
            Ok(json!({ "data": s }))
        }
        "serial.read" => {
            strict(a, &["maxBytes"], "args")?;
            let n = opt_int(a, "maxBytes", 1, MAX_BYTES as i64)?.unwrap_or(MAX_BYTES as i64);
            Ok(json!({ "maxBytes": n }))
        }
        _ => Err(format!("Invalid operation \"{op}\"")),
    }
}

pub fn parse_request(v: &Value) -> R<Request> {
    let m = obj(v, "request")?;
    if m.get("v").and_then(int) != Some(1) {
        return Err("v: expected 1".into());
    }
    let op = m.get("op").and_then(Value::as_str).ok_or("op: required")?;
    if !OPS.contains(&op) {
        return Err(format!("Invalid operation \"{op}\""));
    }
    Ok(Request {
        id: req_uuid(m, "id")?,
        device_id: opt_uuid(m, "deviceId")?,
        generation: opt_int(m, "generation", 1, i64::MAX)?,
        deadline: req_int(m, "deadline", 1, i64::MAX)?,
        lease: opt_uuid(m, "lease")?,
        op: op.to_string(),
        args: parse_args(op, m.get("args").ok_or("args: required")?)?,
    })
}

pub const DEVICE_KINDS: [&str; 4] = ["serial", "mock", "sim", "probe"];
pub fn is_physical(kind: &str) -> bool {
    kind == "serial" || kind == "probe"
}

#[derive(Clone, Debug)]
pub struct Descriptor {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub engine: Option<String>,
    pub board: Option<String>,
    pub generation: i64,
    pub auto_approve: bool,
    pub autonomous_until: Option<i64>,
    pub baud_rate: i64,
}

pub fn parse_descriptor(v: &Value) -> R<Descriptor> {
    let m = obj(v, "device")?;
    strict(
        m,
        &["id", "name", "kind", "engine", "board", "generation", "autoApprove", "autonomousUntil", "baudRate"],
        "device",
    )?;
    let kind = m.get("kind").and_then(Value::as_str).filter(|k| DEVICE_KINDS.contains(k));
    Ok(Descriptor {
        id: req_uuid(m, "id")?,
        name: opt_str(m, "name", 1, 100)?.ok_or("name: required")?,
        kind: kind.ok_or("kind: invalid")?.to_string(),
        engine: opt_str(m, "engine", 0, 40)?,
        board: opt_str(m, "board", 0, 60)?,
        generation: req_int(m, "generation", 1, i64::MAX)?,
        auto_approve: req_bool(m, "autoApprove")?,
        autonomous_until: opt_int(m, "autonomousUntil", 1, i64::MAX)?,
        baud_rate: req_int(m, "baudRate", 300, 4_000_000)?,
    })
}

#[derive(Debug)]
pub enum BrowserMessage {
    Expose(Descriptor),
    Revoke { device_id: String },
    Autonomy { device_id: String, until: Option<i64> },
    Data { device_id: String, generation: i64, data: Vec<u8> },
    Reply { id: String, ok: bool, error: Option<String>, data: Option<String> },
    ProbeEnd { device_id: String },
    FlashEnd { device_id: String },
    Approve { id: String, allow: bool },
    Rpc(Value),
}

pub fn parse_browser_message(v: &Value) -> R<BrowserMessage> {
    let m = obj(v, "message")?;
    let ty = m.get("type").and_then(Value::as_str).ok_or("type: required")?;
    Ok(match ty {
        "expose" => BrowserMessage::Expose(parse_descriptor(m.get("device").ok_or("device: required")?)?),
        "revoke" => BrowserMessage::Revoke { device_id: req_uuid(m, "deviceId")? },
        "probe-end" => BrowserMessage::ProbeEnd { device_id: req_uuid(m, "deviceId")? },
        "flash-end" => BrowserMessage::FlashEnd { device_id: req_uuid(m, "deviceId")? },
        "autonomy" => BrowserMessage::Autonomy {
            device_id: req_uuid(m, "deviceId")?,
            until: match m.get("until") {
                Some(Value::Null) => None,
                Some(_) => Some(req_int(m, "until", 1, i64::MAX)?),
                None => return Err("until: required".into()),
            },
        },
        "data" => BrowserMessage::Data {
            device_id: req_uuid(m, "deviceId")?,
            generation: req_int(m, "generation", 1, i64::MAX)?,
            data: decode_base64(m.get("data").and_then(Value::as_str).ok_or("data: expected a string")?, MAX_BYTES)?,
        },
        "reply" => BrowserMessage::Reply {
            id: req_uuid(m, "id")?,
            ok: req_bool(m, "ok")?,
            error: opt_str(m, "error", 0, 300)?,
            data: match m.get("data") {
                None => None,
                Some(Value::String(s)) => {
                    decode_base64(s, MAX_BYTES)?;
                    Some(s.clone())
                }
                Some(_) => return Err("data: expected a string".into()),
            },
        },
        "approve" => BrowserMessage::Approve { id: req_uuid(m, "id")?, allow: req_bool(m, "allow")? },
        "rpc" => {
            let r = m.get("request").ok_or("request: required")?;
            parse_request(r)?;
            BrowserMessage::Rpc(r.clone())
        }
        _ => return Err(format!("Invalid message type \"{ty}\"")),
    })
}

/// A bridge reply, checked the way the sandbox's bridge service checks it (zod `response`): `{id, ok: true, result}`
/// or `{id, ok: false, error}`. Returns the normalised reply (unknown keys dropped; `result` may be absent).
pub fn parse_response(v: &Value) -> R<Value> {
    let m = obj(v, "response")?;
    let id = req_uuid(m, "id")?;
    match m.get("ok") {
        Some(Value::Bool(true)) => {
            let mut out = json!({"id": id, "ok": true});
            if let Some(r) = m.get("result") {
                out["result"] = r.clone();
            }
            Ok(out)
        }
        Some(Value::Bool(false)) => {
            let error = opt_str(m, "error", 0, 500)?.ok_or("error: required")?;
            Ok(json!({"id": id, "ok": false, "error": error}))
        }
        _ => Err("ok: expected a boolean".into()),
    }
}

// ---- Sandbox side: which device answers on which port ----

/// Port of the first RFC 2217 server; device N (in `order_devices` order) is on RFC2217_PORT_BASE + N.
pub const RFC2217_PORT_BASE: u16 = 2217;
pub const RFC2217_SLOTS: u16 = 8;
/// Port of the first OpenOCD (cmsis-dap tcp) endpoint; probe N is on PROBE_PORT_BASE + N.
pub const PROBE_PORT_BASE: u16 = 4441;
pub const PROBE_SLOTS: u16 = 4;

fn kind_of(d: &Value) -> &str {
    d.get("kind").and_then(Value::as_str).unwrap_or("")
}
/// The order that decides which device answers on which RFC 2217 port: real hardware first, then software devices,
/// each group in the order they were shared. Port 2217 is therefore the first physical device whenever there is one
/// (existing tool invocations keep working); port 2217+N is the Nth device in this order. `device list` prints the
/// same order and each device's URL, so tools never have to guess. Debug probes carry no serial stream, so they never
/// take an RFC 2217 port (see `order_probes`).
pub fn order_devices(devices: &[Value]) -> Vec<Value> {
    let streams = devices.iter().filter(|d| kind_of(d) != "probe");
    let (serial, other): (Vec<&Value>, Vec<&Value>) = streams.partition(|d| kind_of(d) == "serial");
    serial.into_iter().chain(other).cloned().collect()
}
/// Debug probes in the order they were shared: the Nth one answers OpenOCD on port PROBE_PORT_BASE+N.
pub fn order_probes(devices: &[Value]) -> Vec<Value> {
    devices.iter().filter(|d| kind_of(d) == "probe").cloned().collect()
}
/// Ready-to-paste OpenOCD commands for the probe on `port` (OpenOCD master's cmsis-dap TCP backend).
pub fn openocd_config(port: u16) -> String {
    format!("adapter driver cmsis-dap; cmsis-dap backend tcp; cmsis-dap tcp host 127.0.0.1; cmsis-dap tcp port {port}")
}
pub fn rfc2217_url(port: u16) -> String {
    format!("rfc2217://127.0.0.1:{port}")
}

/// JavaScript's `\s` (what `String.prototype.trim` removes): Unicode white space plus the byte order mark.
pub fn js_space(c: char) -> bool {
    c.is_whitespace() || c == '\u{feff}'
}

/// `device send --hex`: white space is ignored; complete byte pairs only, at most MAX_BYTES.
pub fn hex_bytes(input: &str) -> R<Vec<u8>> {
    let s: String = input.chars().filter(|c| !js_space(*c)).collect();
    if !s.len().is_multiple_of(2) || !s.bytes().all(|c| c.is_ascii_hexdigit()) || s.len() > MAX_BYTES * 2 {
        return Err("Enter complete hexadecimal byte pairs (maximum 16 KiB)".into());
    }
    hex::decode(&s).map_err(|e| e.to_string())
}

/// `device send --text`: the text as UTF-8, with the C escapes \r \n \t \0 \\ and \xHH turned into their bytes. A
/// shell leaves "\r" in double quotes as backslash + r, so without this an agent's "print(1)\r" never pressed Enter.
/// Any other backslash is refused rather than guessed at; `\\` sends one backslash.
pub fn text_bytes(input: &str) -> R<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len());
    let mut chars = input.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
            continue;
        }
        match chars.next() {
            Some('r') => out.push(b'\r'),
            Some('n') => out.push(b'\n'),
            Some('t') => out.push(b'\t'),
            Some('0') => out.push(0),
            Some('\\') => out.push(b'\\'),
            Some('x') => {
                let hh: String = chars.by_ref().take(2).collect();
                match u8::from_str_radix(&hh, 16) {
                    Ok(b) if hh.len() == 2 && hh.bytes().all(|c| c.is_ascii_hexdigit()) => out.push(b),
                    _ => return Err(format!("--text: \\x needs two hexadecimal digits (got \\x{hh})")),
                }
            }
            Some(e) => return Err(format!("--text: unknown escape \\{e}; use \\r \\n \\t \\0 \\xHH, or \\\\ for a backslash")),
            None => return Err("--text: a lone \\ at the end; use \\\\ for a backslash".into()),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn port_order_puts_hardware_first_and_probes_apart() {
        assert!(is_physical("probe"));
        let devs: Vec<Value> =
            [("sim", 1), ("probe", 2), ("serial", 3), ("probe", 4)].iter().map(|(k, n)| json!({"kind": k, "n": n})).collect();
        let n = |v: Vec<Value>| v.iter().map(|d| d["n"].as_i64().unwrap()).collect::<Vec<_>>();
        assert_eq!(n(order_devices(&devs)), [3, 1]);
        assert_eq!(n(order_probes(&devs)), [2, 4]);
        assert!(openocd_config(PROBE_PORT_BASE + 1)
            .ends_with("cmsis-dap backend tcp; cmsis-dap tcp host 127.0.0.1; cmsis-dap tcp port 4442"));
        assert_eq!(rfc2217_url(RFC2217_PORT_BASE + 1), "rfc2217://127.0.0.1:2218");
    }
    #[test]
    fn hex_input() {
        assert_eq!(hex_bytes("50 49 4e 47 0a").unwrap(), b"PING\n");
        assert_eq!(hex_bytes("").unwrap(), b"");
        assert!(hex_bytes("5").is_err());
        assert!(hex_bytes("zz").is_err());
        assert!(hex_bytes(&"00".repeat(MAX_BYTES + 1)).is_err());
    }
    #[test]
    fn text_input_unescapes_c_escapes() {
        // What a shell passes for "print(6*7)\r": backslash and r, which must become a carriage return.
        assert_eq!(text_bytes("print(6*7)\\r").unwrap(), b"print(6*7)\r");
        assert_eq!(text_bytes("a\\r\\nb\\tc\\0d").unwrap(), b"a\r\nb\tc\0d");
        assert_eq!(text_bytes("\\x03\\x03").unwrap(), [3, 3]);
        assert_eq!(text_bytes("\\xff\\x0A\\x7f").unwrap(), [0xff, 0x0a, 0x7f]);
        // \\ is one backslash, also right before a letter that would otherwise make an escape.
        assert_eq!(text_bytes("C:\\\\dir\\\\new").unwrap(), b"C:\\dir\\new");
        assert_eq!(text_bytes("\\\\r").unwrap(), b"\\r");
        // Real control characters and UTF-8 pass through unchanged.
        assert_eq!(text_bytes("PING\n").unwrap(), b"PING\n");
        assert_eq!(text_bytes("åäö €").unwrap(), "åäö €".as_bytes());
        assert_eq!(text_bytes("").unwrap(), b"");
        // Anything else is refused, not guessed at.
        assert!(text_bytes("\\q").unwrap_err().contains("unknown escape \\q"));
        assert!(text_bytes("\\é").unwrap_err().contains("unknown escape \\é"));
        assert!(text_bytes("end\\").unwrap_err().contains("lone \\"));
        assert!(text_bytes("\\x4").unwrap_err().contains("two hexadecimal digits"));
        assert!(text_bytes("\\xg0").is_err());
        assert!(text_bytes("\\x+f").is_err());
    }
    #[test]
    fn responses() {
        let id = id();
        let ok = json!({"id":id,"ok":true,"result":{"a":1},"x":2});
        assert_eq!(parse_response(&ok).unwrap(), json!({"id":id,"ok":true,"result":{"a":1}}));
        assert_eq!(parse_response(&json!({"id":id,"ok":false,"error":"no"})).unwrap(), json!({"id":id,"ok":false,"error":"no"}));
        assert!(parse_response(&json!({"id":id,"ok":false})).is_err());
        assert!(parse_response(&json!({"id":id,"ok":false,"error":"x".repeat(501)})).is_err());
        assert!(parse_response(&json!({"id":"nope","ok":true})).is_err());
        assert!(parse_response(&json!({"id":id})).is_err());
    }
    fn id() -> String {
        uuid::Uuid::new_v4().to_string()
    }
    #[test]
    fn rejects_invalid_bytes_oversized_payloads_and_unsupported_ops() {
        assert!(decode_base64("%%%", MAX_BYTES).is_err());
        assert!(decode_base64(&encode_base64(&vec![0; 16385]), MAX_BYTES).is_err());
        assert!(decode_base64(&encode_base64(&vec![0; 16384]), MAX_BYTES).is_ok());
        assert!(parse_request(&json!({"v":1,"id":id(),"op":"flash","args":{},"deadline":1})).is_err());
    }
    #[test]
    fn dap_packet_limits() {
        let r = |data: String| parse_request(&json!({"v":1,"id":id(),"op":"probe.transfer","deadline":5,"args":{"data":data}}));
        assert!(r(encode_base64(&[0; 1024])).is_ok());
        assert!(r(encode_base64(&[0; 1025])).is_err());
        assert!(r(String::new()).is_err());
    }
    #[test]
    fn defaults_and_strictness() {
        let r = parse_request(&json!({"v":1,"id":id(),"op":"serial.configure","deadline":5,"args":{"baudRate":9600},"extra":1})).unwrap();
        assert_eq!(r.args, json!({"baudRate":9600,"dataBits":8,"stopBits":1,"parity":"none","flowControl":"none"}));
        assert!(parse_request(&json!({"v":1,"id":id(),"op":"serial.acquire","deadline":5,"args":{"x":1}})).is_err());
        let rd = parse_request(&json!({"v":1,"id":id(),"op":"serial.read","deadline":5.0,"args":{}})).unwrap();
        assert_eq!(rd.arg_i64("maxBytes"), Some(16384));
    }
    #[test]
    fn flash_open_purpose() {
        let r = |args: Value| parse_request(&json!({"v":1,"id":id(),"op":"flash.open","deadline":5,"args":args}));
        assert_eq!(r(json!({})).unwrap().args, json!({}));
        assert_eq!(r(json!({"purpose":"esptool write-flash"})).unwrap().args, json!({"purpose":"esptool write-flash"}));
        assert!(r(json!({"purpose":"x".repeat(201)})).is_err());
        assert!(r(json!({"seconds":60})).is_err());
        assert!(parse_request(&json!({"v":1,"id":id(),"op":"flash.close","deadline":5,"args":{"x":1}})).is_err());
    }
    #[test]
    fn descriptor_kinds() {
        let d = json!({"id":id(),"name":"Sim","kind":"sim","engine":"esp32sim","generation":1,"autoApprove":true,"baudRate":115200});
        assert!(parse_descriptor(&d).is_ok());
        let mut q = d.clone();
        q["kind"] = json!("quantum");
        assert!(parse_descriptor(&q).is_err());
    }
}
