//! MAXPLAYER: the optional extra request header of a webhook (maxplayerai
//! `docs/specs/webhook-custom-header.md`).
//!
//! A registration of either preset may hold one header, sent with every delivery and
//! `webhook test` next to what the preset sends (`generic`: `X-Maxplayer-Signature`;
//! `claude-routine`: the task token and the Anthropic headers): typically
//! `Authorization: Bearer <key>` for a `generic` wake endpoint that wants its own credential. The name is stored in plain text; the value is sealed like
//! the signing secret and never returned or logged. These rules are checked at `set` and again
//! on every send.

/// Longest accepted header name.
pub const MAX_NAME_LEN: usize = 64;
/// Longest accepted header value, in bytes.
pub const MAX_VALUE_LEN: usize = 4096;

/// Names the relay sets itself or that change how the request is framed or routed, compared
/// case-insensitively. `Proxy-*` and `X-Maxplayer-*` are refused as prefixes: the latter so a
/// receiver can trust that `X-Maxplayer-Signature` came from the relay.
use buzz_db::maxplayer_webhooks::PRESET_CLAUDE_ROUTINE;

const RESERVED: &[&str] = &[
    "host",
    "content-type",
    "content-length",
    "content-encoding",
    "transfer-encoding",
    "connection",
    "keep-alive",
    "upgrade",
    "te",
    "trailer",
    "expect",
    "user-agent",
];
const RESERVED_PREFIXES: &[&str] = &["proxy-", "x-maxplayer-"];
/// Also refused for `claude-routine`: they carry the task token and the API version and beta
/// the preset sends.
const ROUTINE_RESERVED: &[&str] = &["authorization"];
const ROUTINE_RESERVED_PREFIXES: &[&str] = &["anthropic-"];

/// An HTTP token character (RFC 9110 `tchar`).
fn is_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
}

/// A header name for a registration of `preset`: 1-64 token characters, not reserved. The
/// error names the header (names are not secret).
pub fn validate_name(name: &str, preset: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > MAX_NAME_LEN || !name.bytes().all(is_tchar) {
        return Err(format!(
            "header_name must be 1-{MAX_NAME_LEN} characters of an HTTP header name \
             (letters, digits and !#$%&'*+-.^_`|~)"
        ));
    }
    let lower = name.to_ascii_lowercase();
    if RESERVED.contains(&lower.as_str()) || RESERVED_PREFIXES.iter().any(|p| lower.starts_with(p))
    {
        return Err(format!(
            "header {name} is set by the relay or not allowed; reserved: Host, Content-Type, \
             Content-Length, Content-Encoding, Transfer-Encoding, Connection, Keep-Alive, \
             Upgrade, TE, Trailer, Expect, User-Agent, Proxy-* and X-Maxplayer-*"
        ));
    }
    if preset == PRESET_CLAUDE_ROUTINE
        && (ROUTINE_RESERVED.contains(&lower.as_str())
            || ROUTINE_RESERVED_PREFIXES
                .iter()
                .any(|p| lower.starts_with(p)))
    {
        return Err(format!(
            "header {name} is set by the claude-routine preset (it carries the task token and \
             the Anthropic API headers); reserved there: Authorization and anthropic-*"
        ));
    }
    Ok(())
}

/// A header value: 1-4096 bytes of printable ASCII, spaces and tabs only inside. The error
/// never contains the value.
pub fn validate_value(value: &str) -> Result<(), &'static str> {
    let ok_byte = |b: u8| b == b'\t' || (0x20..0x7f).contains(&b);
    if value.is_empty()
        || value.len() > MAX_VALUE_LEN
        || !value.bytes().all(ok_byte)
        || value.starts_with([' ', '\t'])
        || value.ends_with([' ', '\t'])
    {
        return Err(
            "header_value must be 1-4096 printable ASCII characters (spaces allowed \
                    inside, not at either end; no line breaks)",
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use buzz_db::maxplayer_webhooks::PRESET_GENERIC;

    #[test]
    fn names_are_http_tokens_and_not_reserved() {
        for good in [
            "Authorization",
            "X-Api-Key",
            "x-goog-api-key",
            "CF-Access-Client-Id",
            "a",
        ] {
            assert!(validate_name(good, PRESET_GENERIC).is_ok(), "{good}");
            assert!(validate_name(good, PRESET_CLAUDE_ROUTINE).is_ok() || good == "Authorization");
        }
        let long = "a".repeat(MAX_NAME_LEN + 1);
        for bad in [
            "",
            "Bad Name",
            "Bad:Name",
            "Bad\nName",
            "Ünicode",
            long.as_str(),
        ] {
            assert!(validate_name(bad, PRESET_GENERIC).is_err(), "{bad:?}");
        }
        for reserved in [
            "Host",
            "content-type",
            "Content-Length",
            "Transfer-Encoding",
            "CONNECTION",
            "TE",
            "User-Agent",
            "Proxy-Authorization",
            "X-Maxplayer-Signature",
            "x-maxplayer-anything",
        ] {
            for preset in [PRESET_GENERIC, PRESET_CLAUDE_ROUTINE] {
                let e = validate_name(reserved, preset).unwrap_err();
                assert!(e.contains("reserved"), "{reserved}: {e}");
            }
        }
    }

    #[test]
    fn claude_routine_also_reserves_its_own_headers() {
        for name in [
            "Authorization",
            "authorization",
            "anthropic-version",
            "Anthropic-Beta",
        ] {
            let e = validate_name(name, PRESET_CLAUDE_ROUTINE).unwrap_err();
            assert!(e.contains("claude-routine"), "{name}: {e}");
            assert!(validate_name(name, PRESET_GENERIC).is_ok(), "{name}");
        }
        assert!(validate_name("X-Trace-Id", PRESET_CLAUDE_ROUTINE).is_ok());
    }

    #[test]
    fn values_are_one_printable_line_and_never_echoed() {
        assert!(validate_value("Bearer abc.def-123").is_ok());
        assert!(validate_value("a\tb").is_ok());
        assert!(validate_value(&"v".repeat(MAX_VALUE_LEN)).is_ok());
        for bad in [
            "",
            " Bearer x",
            "Bearer x ",
            "Bearer x\r\nX-Evil: 1",
            "Bearer x\n",
            "caf\u{e9}",
            "nul\0",
        ] {
            let e = validate_value(bad).unwrap_err();
            assert!(!e.contains("Bearer x"), "{e}");
        }
        assert!(validate_value(&"v".repeat(MAX_VALUE_LEN + 1)).is_err());
    }
}
