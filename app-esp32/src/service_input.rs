pub fn parse_digest_prefix(digest: &str) -> Result<[u8; 8], String> {
    if digest.len() < 16 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("digest must contain at least 16 hex characters".into());
    }
    let mut prefix = [0; 8];
    for (index, byte) in prefix.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&digest[index * 2..index * 2 + 2], 16)
            .map_err(|_| "invalid hex digest")?;
    }
    Ok(prefix)
}

pub fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    let mut end = text.len().min(max_bytes);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

pub fn wifi_credentials_error(ssid: &str, password: &str) -> Option<&'static str> {
    if ssid.is_empty() {
        Some("SSID is required")
    } else if ssid.len() > 32 {
        Some("SSID must be at most 32 bytes")
    } else if !password.is_empty() && !(8..=64).contains(&password.len()) {
        Some("WiFi password must be 8 to 64 bytes, or empty for an open network")
    } else {
        None
    }
}

#[derive(Clone, Debug)]
pub struct Network {
    pub name: String,
    pub secured: bool,
    pub rssi: i8,
}

/// Why the board couldn't join the saved network when it started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotJoined {
    NotFound,
    Refused,
    Failed,
}

const MAX_NETWORKS: usize = 16;

pub fn network_list(mut found: Vec<Network>) -> Vec<Network> {
    found.sort_by_key(|network| std::cmp::Reverse(network.rssi));
    let mut seen = std::collections::HashSet::new();
    found.retain(|network| !network.name.is_empty() && seen.insert(network.name.clone()));
    found.truncate(MAX_NETWORKS);
    found
}

fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn without_comments(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        rest = rest[start..]
            .find("-->")
            .map_or("", |end| &rest[start + end + 3..]);
    }
    out.push_str(rest);
    out
}

pub fn setup_page(
    template: &str,
    networks: &[Network],
    not_joined: Option<&(String, NotJoined)>,
    log_in_first: bool,
) -> String {
    let entries: String = networks
        .iter()
        .map(|network| {
            let name = escape_html(&network.name);
            let (lock, security) = if network.secured {
                ("lock", "Secured")
            } else {
                ("open", "Open network")
            };
            let (icon, signal) = match network.rssi {
                -60.. => ("strong", "Strong signal"),
                -70.. => ("fair", "Fair signal"),
                _ => ("weak", "Weak signal"),
            };
            let checked = match not_joined {
                Some((saved, _)) if *saved == network.name => " checked",
                _ => "",
            };
            format!(
                r##"<label><input type="radio" name="ssid" form="known" value="{name}" required{checked}><span>{name}</span><svg viewBox="0 0 24 24" role="img" aria-label="{security}"><use href="#{lock}"/></svg><svg viewBox="0 0 24 24" role="img" aria-label="{signal}"><use href="#{icon}"/></svg></label>"##
            )
        })
        .collect();
    let mut page = without_comments(template).replace("{{networks}}", &entries);
    if log_in_first {
        page = page.replace(
            r#"<div id="nets">"#,
            r#"<p><a href="/login?next=/">Log in</a> before saving WiFi settings.</p><div id="nets">"#,
        );
    }
    if let Some((saved, why)) = not_joined {
        let name = escape_html(saved);
        let message = match why {
            NotJoined::Refused => {
                format!("Couldn’t join “{name}”. Check the password and try again.")
            }
            NotJoined::NotFound => format!(
                "Couldn’t find “{name}”. The board tries again every 5 minutes while no one is connected to the setup network."
            ),
            NotJoined::Failed => {
                format!("Couldn’t connect to “{name}”. Check your router and try again.")
            }
        };
        page = page
            .replace("<title>", "<title>WiFi connection failed · ")
            .replace(
                r#"<p id="choose">"#,
                &format!(r#"<p class="why">{message}</p><p id="choose">"#),
            );
    }
    page
}

pub fn setup_saved_page(template: &str, serial: Option<u32>) -> String {
    let host = serial.map_or("minidsp".to_string(), |serial| format!("minidsp-{serial}"));
    template.replace("{{address}}", &format!("{host}.local:5380"))
}

pub fn setup_error_page(template: &str, message: &str) -> String {
    template.replace("{{message}}", &escape_html(message))
}

pub fn captive_dns_reply(query: &[u8], ip: [u8; 4]) -> Option<Vec<u8>> {
    let mut end = 12;
    loop {
        match usize::from(*query.get(end)?) {
            0 => break,
            label @ 1..=63 => end += 1 + label,
            _ => return None,
        }
    }
    let question = query.get(12..end + 5)?;
    let is_a = query[end + 1..end + 3] == [0, 1];
    let mut reply = query[..2].to_vec();
    reply.extend_from_slice(&[0x81, 0x80, 0, 1, 0, u8::from(is_a), 0, 0, 0, 0]);
    reply.extend_from_slice(question);
    if is_a {
        reply.extend_from_slice(&[0xC0, 0x0C, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4]);
        reply.extend_from_slice(&ip);
    }
    Some(reply)
}

const MAX_JSON_DEPTH: usize = 16;

pub fn parse_json<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, serde_json::Error> {
    let (mut depth, mut in_string, mut escaped) = (0usize, false, false);
    for byte in body {
        match byte {
            _ if escaped => escaped = false,
            b'\\' if in_string => escaped = true,
            b'"' => in_string = !in_string,
            _ if in_string => {}
            b'[' | b'{' => depth += 1,
            b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
        if depth > MAX_JSON_DEPTH {
            return Err(serde::de::Error::custom("nested too deeply"));
        }
    }
    serde_json::from_slice(body)
}

pub fn read_body<E>(
    declared_len: Option<usize>,
    max_len: usize,
    mut read: impl FnMut(&mut [u8]) -> Result<usize, E>,
) -> Result<Vec<u8>, (u16, &'static str)> {
    if declared_len.is_some_and(|len| len > max_len) {
        return Err((413, "request body too large"));
    }
    let mut body = Vec::with_capacity(declared_len.unwrap_or(0));
    let mut buf = [0; 512];
    loop {
        let remaining = match declared_len {
            Some(len) => len - body.len(),
            None => max_len.saturating_sub(body.len()).saturating_add(1),
        };
        if remaining == 0 {
            return Ok(body);
        }
        let read_len = remaining.min(buf.len());
        let count = read(&mut buf[..read_len]).map_err(|_| (400, "failed to read request body"))?;
        if count == 0 {
            return if declared_len.is_some_and(|len| len != body.len()) {
                Err((400, "incomplete request body"))
            } else {
                Ok(body)
            };
        }
        if count > max_len.saturating_sub(body.len()) {
            return Err((413, "request body too large"));
        }
        body.extend_from_slice(&buf[..count]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn digest_rejects_utf8_and_non_hex_without_panicking() {
        for digest in [
            "a€00000000000000",
            "000000000000000g",
            "0000",
            "0000000000000000é",
        ] {
            assert!(parse_digest_prefix(digest).is_err());
        }
        assert_eq!(
            parse_digest_prefix("0123456789AbCdEf").unwrap(),
            [1, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef]
        );
    }

    #[test]
    fn text_limit_preserves_char_boundaries() {
        let text = format!("{}é", "a".repeat(255));
        assert_eq!(truncate_utf8(&text, 256), &text[..255]);
        assert_eq!(truncate_utf8("€é", 3), "€");
    }

    #[test]
    fn json_nesting_is_limited_and_brackets_inside_text_do_not_count() {
        let parse = |body: String| parse_json::<serde_json::Value>(body.as_bytes());
        let nested = |depth: usize| "[".repeat(depth) + &"]".repeat(depth);
        assert!(parse(nested(120)).is_err());
        assert!(parse(nested(17)).is_err());
        assert!(parse(nested(16)).is_ok());
        assert!(parse(format!(r#"["{}\"{}"]"#, "[".repeat(40), "{".repeat(40))).is_ok());
    }

    #[test]
    fn body_reads_fragments_and_rejects_truncation_and_overflow() {
        let body = br#"{"entryId":"0123456789abcdef"}"#;
        let mut remaining = body.as_slice();
        assert_eq!(
            read_body(Some(body.len()), 100, |buf| {
                remaining.read(&mut buf[..1])
            })
            .unwrap(),
            body
        );
        let mut short = &body[..5];
        assert_eq!(
            read_body(Some(body.len()), 100, |buf| short.read(buf))
                .unwrap_err()
                .0,
            400
        );
        assert_eq!(
            read_body::<()>(Some(101), 100, |_| panic!()).unwrap_err().0,
            413
        );
        let mut remaining = body.as_slice();
        assert_eq!(
            read_body(None, 5, |buf| remaining.read(buf)).unwrap_err().0,
            413
        );
    }
}
