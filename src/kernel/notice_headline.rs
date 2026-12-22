// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Notice headline sanitisation for Phase 20 (RFC 0246 section 6).
//!
//! A notice headline is the only signal text that leaves the ledger through the Inbox, so it
//! passes the Phase 19 [`sanitise_headline`] first and then the notice-specific rules:
//!
//! 1. path tokens (Unix absolute, home-relative, Windows drive letters and UNC shares) are
//!    replaced by `[path]`;
//! 2. credential patterns (`key=value` assignments, `Key: value` headers, `Bearer` tokens,
//!    `AKIA` access key ids, `sk-` style keys, URL user-info and PEM `-----BEGIN` blocks) are
//!    replaced by `[credential]`;
//! 3. anything still longer than [`MAX_NOTICE_HEADLINE_BYTES`] is replaced by `[redacted]`.
//!
//! The function is pure and idempotent: neither marker contains a path or credential shape.

use super::signal_headline::{MAX_HEADLINE_BYTES, sanitise_headline};

/// Maximum notice headline length in bytes before the whole line is redacted.
pub const MAX_NOTICE_HEADLINE_BYTES: usize = MAX_HEADLINE_BYTES;

/// Marker that replaces a path token.
pub const PATH_MARKER: &str = "[path]";
/// Marker that replaces a credential.
pub const CREDENTIAL_MARKER: &str = "[credential]";
/// Marker that replaces an oversized headline.
pub const REDACTED_MARKER: &str = "[redacted]";

/// Credential keys, matched case-insensitively; `=` and `:` forms share one scanner.
const CREDENTIAL_KEYS: [&str; 16] = [
    "token=",
    "password=",
    "secret=",
    "api_key=",
    "apikey=",
    "api-key=",
    "private_key=",
    "authorization=",
    "token:",
    "password:",
    "secret:",
    "api_key:",
    "apikey:",
    "api-key:",
    "private_key:",
    "authorization:",
];

/// Returns the Inbox-safe form of a signal headline.
pub fn sanitise_notice_headline(raw: &str) -> String {
    // The Phase 19 sanitiser cuts at 512 bytes (already applied where the signal is stored). A
    // credential that straddles the cut keeps only its prefix and a short tail, too short for
    // the length rules below, so the cut token is redacted whenever the input is at the limit,
    // which is the only shape a truncated line can have here.
    let truncated = raw.len() >= MAX_HEADLINE_BYTES;
    let base = sanitise_headline(raw);
    let stripped = strip_credentials(&strip_paths(&base));
    let stripped = if truncated {
        redact_cut_credential(stripped)
    } else {
        stripped
    };
    if stripped.len() > MAX_NOTICE_HEADLINE_BYTES {
        return REDACTED_MARKER.to_string();
    }
    stripped
}

/// Prefixes that must start the last token of a truncated line to mark it as a credential.
const CUT_CREDENTIAL_PREFIXES: [&str; 4] = ["sk-", "bearer", "akia", "-----begin"];

/// Keys with their terminator; they may sit anywhere inside the last token (`access_token=`).
const CUT_CREDENTIAL_KEYS: [&str; 6] = [
    "token=",
    "token:",
    "password=",
    "password:",
    "secret=",
    "api_key=",
];

fn redact_cut_credential(text: String) -> String {
    let start = text.rfind(is_separator).map_or(0, |index| index + 1);
    // Punctuation glued to the token (`[sk-…`) does not make it a different key; it is kept.
    let token = text[start..].trim_start_matches(['(', '[', '`', '<', '\'']);
    let prefix_len = text[start..].len() - token.len();
    let lowered = token.to_ascii_lowercase();
    let keyed = CUT_CREDENTIAL_PREFIXES
        .iter()
        .any(|prefix| lowered.starts_with(prefix))
        || CUT_CREDENTIAL_KEYS.iter().any(|key| lowered.contains(key));
    // `scheme://user:` is a user-info password whose `@` anchor was cut away. A host with a
    // port (`example.com:8443`, `[::1]:8080`) is not user-info and keeps its text.
    let user_info = token.contains("://")
        && token.split_once("://").is_some_and(|(_, authority)| {
            !authority.contains('@')
                && authority.split(':').next().is_some_and(|user| {
                    !user.is_empty() && !user.contains('.') && !user.starts_with('[')
                })
        });
    if keyed || user_info {
        let mut output = text[..start + prefix_len].to_string();
        output.push_str(CREDENTIAL_MARKER);
        return output;
    }
    text
}
/// Token boundaries: a token is a maximal run of characters that are not ASCII whitespace or
/// one of the structural separators that commonly terminate a value (`&`, `,`, `;`, `"`, `?`).
fn is_separator(character: char) -> bool {
    character.is_ascii_whitespace() || matches!(character, '&' | ',' | ';' | '"' | '?')
}

/// Splits `text` into alternating separator and token spans, preserving every byte.
fn token_spans(text: &str) -> Vec<(usize, usize, bool)> {
    let mut spans = Vec::new();
    if text.is_empty() {
        return spans;
    }
    let mut start = 0;
    let mut in_token = !is_separator(text.chars().next().expect("non-empty text"));
    for (index, character) in text.char_indices().skip(1) {
        let token = !is_separator(character);
        if token != in_token {
            spans.push((start, index, in_token));
            start = index;
            in_token = token;
        }
    }
    if start < text.len() {
        spans.push((start, text.len(), in_token));
    }
    spans
}

/// Replaces whitespace-separated path tokens with [`PATH_MARKER`].
fn strip_paths(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut last = 0;
    for &(start, end, is_token) in token_spans(text).iter() {
        if is_token && is_path_token(&text[start..end]) {
            output.push_str(&text[last..start]);
            output.push_str(PATH_MARKER);
            last = end;
        }
    }
    output.push_str(&text[last..]);
    output
}

fn is_path_token(token: &str) -> bool {
    let bytes = token.as_bytes();
    if token.starts_with('/') && token.len() > 1 {
        return true;
    }
    if token.starts_with("~/") {
        return true;
    }
    if let Some(rest) = token.strip_prefix(r"\\") {
        // UNC: `\\server\share\...`
        return rest.contains('\\') && !rest.starts_with('\\');
    }
    if bytes.len() >= 4 {
        let drive = bytes[0].is_ascii_alphabetic();
        let separator = bytes[1] == b':' && (bytes[2] == b'\\' || bytes[2] == b'/');
        if drive && separator {
            return true;
        }
    }
    false
}

/// End of the value that starts at `start`: a quoted string runs to its closing quote, otherwise
/// the value ends at the next separator (or at the end of the text).
fn value_end(text: &str, start: usize) -> usize {
    match text[start..].chars().next() {
        None => start,
        Some('"') => text[start + 1..]
            .find('"')
            .map_or(text.len(), |offset| start + 1 + offset + 1),
        Some(_) => text[start..]
            .find(is_separator)
            .map_or(text.len(), |offset| start + offset),
    }
}

/// End of a key body that starts at `start`: exactly `len` key characters, or at least `len`
/// followed by a non-key character. Returns `None` when the body is too short or too long.
fn key_body_end(
    text: &str,
    start: usize,
    len: usize,
    exact: bool,
    is_key: fn(u8) -> bool,
) -> Option<usize> {
    let mut offset = start;
    while let Some(character) = text[offset..].chars().next() {
        if character.len_utf8() != 1 || !is_key(character as u8) {
            break;
        }
        offset += 1;
    }
    let seen = offset - start;
    if (exact && seen != len) || (!exact && seen < len) {
        return None;
    }
    Some(offset)
}

fn is_aws_key_byte(byte: u8) -> bool {
    byte.is_ascii_uppercase() || byte.is_ascii_digit()
}

/// Any byte that is part of a whitespace/separator delimited value.
fn is_value_byte(byte: u8) -> bool {
    !byte.is_ascii_whitespace() && !matches!(byte, b'&' | b',' | b';' | b'"' | b'?')
}

fn is_sk_key_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

/// True when `start` is at the beginning of the text or after a character that is not a letter,
/// digit, `_` or `-`, so `task-<uuid>` is not mistaken for an `sk-` key.
fn starts_at_word(text: &str, start: usize) -> bool {
    text[..start].chars().next_back().is_none_or(|character| {
        !character.is_alphanumeric() && character != '_' && character != '-'
    })
}

/// Replaces credential shapes with [`CREDENTIAL_MARKER`].
fn strip_credentials(text: &str) -> String {
    let lowered = text.to_ascii_lowercase();
    let mut ranges: Vec<(usize, usize)> = Vec::new();

    // `key=value` assignments and `Key: value` headers. The key may be glued to a longer word
    // (`access_token=`), so the range starts at the beginning of the token that contains it.
    for key in CREDENTIAL_KEYS {
        let mut search_from = 0;
        while let Some(position) = lowered[search_from..].find(key) {
            let terminator = search_from + position + key.len() - 1;
            let start = text[..terminator]
                .rfind(is_separator)
                .map_or(0, |index| index + 1);
            // `Key: value` headers and `key= value` carry their value after the whitespace.
            let mut value_start = terminator + 1;
            while text[value_start..]
                .chars()
                .next()
                .is_some_and(|character| character.is_ascii_whitespace())
            {
                value_start += 1;
            }
            let end = if text[value_start..].chars().next().is_some_and(is_separator)
                && !text[value_start..].starts_with('"')
            {
                terminator + 1
            } else {
                value_end(text, value_start)
            };
            // `Authorization: <scheme> <token>` (either separator) carries two tokens; the
            // scheme alone is not the secret, so the second token is part of the value.
            let second_token = text[end..]
                .chars()
                .next()
                .is_some_and(|character| character.is_ascii_whitespace());
            let end = if matches!(key, "authorization:" | "authorization=") && second_token {
                value_end(
                    text,
                    end + text[end..].chars().next().map_or(1, char::len_utf8),
                )
            } else {
                end
            };
            ranges.push((start, end.max(start)));
            search_from = terminator + 1;
        }
    }

    // `Bearer <token>` (case-insensitive scheme followed by whitespace).
    let mut search_from = 0;
    while let Some(position) = lowered[search_from..].find("bearer") {
        let start = search_from + position;
        let after_scheme = start + "bearer".len();
        let value_start = after_scheme
            + text[after_scheme..]
                .chars()
                .take_while(|character| character.is_ascii_whitespace())
                .map(char::len_utf8)
                .sum::<usize>();
        // A credential is `Bearer` at a word start followed by a token of at least 8 key
        // characters; prose such as "the bearer of bad news" is left alone.
        let is_credential = starts_at_word(text, start)
            && value_start > after_scheme
            && key_body_end(text, value_start, 8, false, is_value_byte)
                .is_some_and(|end| end == value_end(text, value_start));
        if is_credential {
            let end = value_end(text, value_start);
            ranges.push((start, end));
            search_from = end;
        } else {
            search_from = after_scheme;
        }
    }

    // AWS access key ids (`AKIA` + exactly 16 upper-case alphanumerics or digits) and `sk-`
    // style keys (`sk-` + at least 20 key characters).
    for (prefix, len, exact, is_key) in [
        ("AKIA", 16usize, true, is_aws_key_byte as fn(u8) -> bool),
        ("sk-", 20, false, is_sk_key_byte),
    ] {
        let mut search_from = 0;
        while let Some(position) = text[search_from..].find(prefix) {
            let start = search_from + position;
            let body_start = start + prefix.len();
            match key_body_end(text, body_start, len, exact, is_key)
                .filter(|_| starts_at_word(text, start))
            {
                Some(end) => {
                    ranges.push((start, end));
                    search_from = end;
                }
                None => search_from = body_start,
            }
        }
    }

    // URL user-info: `scheme://user:password@host` loses everything between `//` and `@`.
    for &(start, end, is_token) in token_spans(text).iter() {
        if !is_token {
            continue;
        }
        let Some(scheme_end) = text[start..end].find("://") else {
            continue;
        };
        let authority_start = start + scheme_end + 3;
        let authority_end = text[authority_start..end]
            .find('/')
            .map_or(end, |offset| authority_start + offset);
        if let Some(at) = text[authority_start..authority_end].find('@') {
            ranges.push((authority_start, authority_start + at + 1));
        }
    }

    // PEM blocks: from `-----BEGIN` to the closing `-----` of the header line, or to the end of
    // the headline when the block is truncated.
    let mut search_from = 0;
    while let Some(position) = text[search_from..].find("-----BEGIN") {
        let start = search_from + position;
        let end = text[start + 10..]
            .find("-----")
            .map_or(text.len(), |offset| start + 10 + offset + 5);
        ranges.push((start, end));
        search_from = end;
    }

    ranges.sort_unstable();
    let mut output = String::with_capacity(text.len());
    let mut last = 0;
    for (start, end) in ranges {
        if start > last {
            output.push_str(&text[last..start]);
        }
        if end > last {
            output.push_str(CREDENTIAL_MARKER);
            last = end;
        }
    }
    output.push_str(&text[last..]);
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_unix_home_drive_and_unc_paths() {
        assert_eq!(
            strip_paths("read /etc/passwd and ~/.ssh/id_rsa then C:\\Users\\bob\\k.txt"),
            "read [path] and [path] then [path]"
        );
        assert_eq!(
            strip_paths(r"copied \\fileserver\share\report.doc"),
            "copied [path]"
        );
    }

    #[test]
    fn keeps_words_that_only_resemble_paths() {
        assert_eq!(
            strip_paths("and/or 3/4 a:b c:/ / alone"),
            "and/or 3/4 a:b c:/ / alone"
        );
        assert_eq!(strip_paths("see /root and /etc"), "see [path] and [path]");
    }

    #[test]
    fn strips_assignments_headers_bearer_keys_and_pem() {
        assert_eq!(
            strip_credentials("token=abc123 Bearer xyz.pqr-1234 AKIAIOSFODNN7EXAMPLE"),
            "[credential] [credential] [credential]"
        );
        assert_eq!(
            strip_credentials("https://h/cb?access_token=abc123&x=1"),
            "https://h/cb?[credential]&x=1"
        );
        assert_eq!(
            strip_credentials(
                "Password: hunter2 X-Api-Key: k1 token=\"quoted value\" apikey=\"q v\""
            ),
            "[credential] [credential] [credential] [credential]"
        );
        assert_eq!(
            strip_credentials("bearer	abcdefghijklmnopqrst sk-abcdefghij0123456789 tail"),
            "[credential] [credential] tail"
        );
        assert_eq!(
            strip_credentials("clone https://bob:hunter2@host/x?y=1"),
            "clone https://[credential]host/x?y=1"
        );
        assert_eq!(
            strip_credentials("Authorization: Basic dXNlcjpwYXNz"),
            "[credential]"
        );
        assert_eq!(
            strip_credentials(
                "api-key=abc123 private_key=\"q v\" authorization=Bearer xyz.pqr-1234"
            ),
            "[credential] [credential] [credential]"
        );
        assert_eq!(
            strip_credentials("authorization_level=3 tokenizer=1 x-api-key-id=1"),
            "authorization_level=3 tokenizer=1 x-api-key-id=1"
        );
        assert_eq!(
            strip_credentials("Password:\thunter2 token=\tabc Authorization:\tBearer abc"),
            "[credential] [credential] [credential]"
        );
        assert_eq!(
            strip_credentials("-----BEGIN PRIVATE KEY-----\nMIIEow"),
            "[credential]\nMIIEow"
        );
    }

    #[test]
    fn keeps_non_credentials() {
        assert_eq!(
            strip_credentials("tokenizer=1 sk-short task bearer"),
            "tokenizer=1 sk-short task bearer"
        );
        // No left word boundary and no long token: prose stays intact.
        assert_eq!(
            strip_credentials(
                "task-01a28390-932f-7402-a647-abe49629cd3f the bearer of bad news forbearer x"
            ),
            "task-01a28390-932f-7402-a647-abe49629cd3f the bearer of bad news forbearer x"
        );
        assert_eq!(
            strip_credentials("AKIAIOSFODNN7EXAMPLEX"),
            "AKIAIOSFODNN7EXAMPLEX"
        );
    }

    #[test]
    fn multibyte_input_never_panics_or_splits() {
        assert_eq!(
            strip_credentials("AKIA\u{952e}\u{952e} bearer\u{952e}"),
            "AKIA\u{952e}\u{952e} bearer\u{952e}"
        );
        assert_eq!(
            sanitise_notice_headline("\u{4e2d}\u{6587} /\u{8def}\u{5f84}/x token=\u{503c}"),
            "\u{4e2d}\u{6587} [path] [credential]"
        );
        assert_eq!(sanitise_notice_headline(""), "");
        assert_eq!(sanitise_notice_headline("   "), "   ");
    }

    #[test]
    fn notice_sanitisation_is_idempotent_and_redacts_oversize_results() {
        let input = "token=abc123 /etc/passwd\u{1b}[31m";
        let once = sanitise_notice_headline(input);
        assert_eq!(once, "[credential] [path]");
        assert_eq!(sanitise_notice_headline(&once), once);

        // Each short path token grows into a longer marker, so the Phase 19 truncation alone
        // cannot keep the result under the limit.
        // A credential cut by the 512-byte boundary keeps only a short tail; the cut token is
        // redacted because the input was truncated.
        // Production shape: the signal storage already applied the Phase 19 cut, so the input is
        // exactly 512 bytes and ends inside the key body.
        let at_limit = |tail: &str| {
            let raw = format!("{} {tail}", "x".repeat(MAX_HEADLINE_BYTES - 1 - tail.len()));
            let stored = sanitise_headline(&raw);
            assert_eq!(stored.len(), MAX_HEADLINE_BYTES);
            sanitise_notice_headline(&stored)
        };
        let at_limit_expected = |tail: &str, replacement: &str| {
            format!(
                "{} {replacement}",
                "x".repeat(MAX_HEADLINE_BYTES - 1 - tail.len())
            )
        };
        assert_eq!(
            at_limit("sk-abcdefghij"),
            at_limit_expected("sk-abcdefghij", CREDENTIAL_MARKER),
            "a cut sk- body is replaced by the marker"
        );
        assert_eq!(
            at_limit("https://bob:hunter2"),
            at_limit_expected("https://bob:hunter2", CREDENTIAL_MARKER),
            "a user-info password whose @ was cut away is replaced"
        );
        assert_eq!(
            at_limit("https://example.com:8443"),
            at_limit_expected("https://example.com:8443", "https://example.com:8443"),
            "a host with a port is not user-info"
        );
        assert_eq!(
            at_limit("[sk-abcdefghij"),
            format!(
                "{} [{CREDENTIAL_MARKER}",
                "x".repeat(MAX_HEADLINE_BYTES - 1 - "[sk-abcdefghij".len())
            ),
            "punctuation glued to a cut key is kept, the key body is redacted"
        );
        assert_eq!(
            at_limit("task-01a2"),
            at_limit_expected("task-01a2", "task-01a2"),
            "a task id is not an sk- key"
        );
        assert_eq!(
            at_limit("done"),
            at_limit_expected("done", "done"),
            "an ordinary tail stays"
        );
        // Growing past the limit is answered by the whole-line fallback.
        let grown = sanitise_notice_headline(&format!("{} sk-abcdefghij", "x".repeat(505)));
        assert_eq!(grown, REDACTED_MARKER);
        assert_eq!(
            sanitise_notice_headline("note sk-abcdefghij"),
            "note sk-abcdefghij"
        );

        let expanded = vec!["/a/b"; 200].join(" ");
        assert_eq!(sanitise_notice_headline(&expanded), REDACTED_MARKER);
    }
}
