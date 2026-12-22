// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Headline sanitisation for Phase 19 signals (RFC 0229 A8).
//!
//! A headline originates from a file name or an untrusted feed title and ends up in logs and
//! terminals, so it is reduced to plain text in a fixed, deterministic order:
//!
//! 1. terminal control sequences are removed whole, each by its own termination rule;
//! 2. every remaining `Cc`, `Zl` and `Zp` character is removed;
//! 3. the result is truncated to at most [`MAX_HEADLINE_BYTES`] on a UTF-8 boundary.
//!
//! The function is pure and idempotent; the storage layer rejects headlines that were not
//! produced by it, so no control sequence can reach the database by accident.

/// Maximum headline length in bytes (RFC 0229 A8).
pub const MAX_HEADLINE_BYTES: usize = 512;

const ESC: char = '\u{1b}';
const BEL: char = '\u{07}';
const ST: char = '\u{9c}';
/// CAN and SUB abort a control sequence in progress (ECMA-48 section 5.5).
const CANCEL: [char; 2] = ['\u{18}', '\u{1a}'];

/// CSI / OSC / string introducers in their 7-bit (`ESC x`) and 8-bit C1 forms.
#[derive(Clone, Copy)]
enum Introducer {
    Csi,
    Osc,
    String,
    Other,
}

fn introducer_after_esc(next: char) -> Introducer {
    match next {
        '[' => Introducer::Csi,
        ']' => Introducer::Osc,
        'P' | 'X' | '^' | '_' => Introducer::String,
        _ => Introducer::Other,
    }
}

fn introducer_c1(char: char) -> Introducer {
    match char {
        '\u{9b}' => Introducer::Csi,
        '\u{9d}' => Introducer::Osc,
        '\u{90}' | '\u{98}' | '\u{9e}' | '\u{9f}' => Introducer::String,
        _ => Introducer::Other,
    }
}

fn is_c1(char: char) -> bool {
    ('\u{80}'..='\u{9f}').contains(&char)
}

fn is_general_category_removed(char: char) -> bool {
    matches!(char, '\u{2028}' | '\u{2029}') || char.is_control()
}

/// Consumes a CSI sequence starting at `index` (the byte after the introducer).
/// Returns the index just past its final byte, or the end of the text when unterminated. CAN /
/// SUB cancel the sequence; an embedded `ESC` aborts it and is left for the caller.
fn skip_csi(chars: &[char], mut index: usize) -> usize {
    while index < chars.len() {
        let char = chars[index];
        if char == ESC {
            break;
        }
        index += 1;
        if CANCEL.contains(&char) {
            break;
        }
        if ('\u{40}'..='\u{7e}').contains(&char) {
            break;
        }
    }
    index
}

/// Consumes an OSC sequence (BEL or ST terminated) or a DCS / SOS / PM / APC string (ST only).
///
/// `abort_on_esc` follows the terminal convention that an `ESC` other than ST ends an OSC
/// string and starts a new sequence; DCS / SOS / PM / APC strings end with ST only (RFC 0229 A8),
/// so any other `ESC` inside their payload is swallowed with the payload.
fn skip_string(
    chars: &[char],
    mut index: usize,
    bel_terminates: bool,
    abort_on_esc: bool,
) -> usize {
    while index < chars.len() {
        let char = chars[index];
        index += 1;
        if CANCEL.contains(&char) {
            break;
        }
        if char == ST || (bel_terminates && char == BEL) {
            break;
        }
        if char == ESC {
            if index < chars.len() && chars[index] == '\\' {
                index += 1;
                break;
            }
            if abort_on_esc {
                // Any other ESC aborts the string and starts a new sequence.
                index -= 1;
                break;
            }
        }
    }
    index
}

/// Consumes an `ESC Fe` / `ESC nF` sequence: optional intermediates `0x20–0x2F`, then one final
/// byte `0x30–0x7E`. C0 controls embedded in the sequence are executed by the terminal and do not
/// end it, so they are skipped; CAN / SUB abort the sequence; a new `ESC` starts a new one and is
/// left for the caller.
fn skip_esc_sequence(chars: &[char], mut index: usize) -> usize {
    while let Some(char) = chars.get(index) {
        if *char == ESC {
            break;
        }
        index += 1;
        if CANCEL.contains(char) || ('\u{30}'..='\u{7e}').contains(char) {
            break;
        }
        let embedded_control = char.is_control();
        if !(embedded_control || ('\u{20}'..='\u{2f}').contains(char)) {
            break;
        }
    }
    index
}

/// Removes terminal control sequences and `Cc` / `Zl` / `Zp` characters, then truncates to
/// [`MAX_HEADLINE_BYTES`] without splitting a code point.
pub fn sanitise_headline(raw: &str) -> String {
    let chars: Vec<char> = raw.chars().collect();
    let mut kept = String::with_capacity(raw.len().min(MAX_HEADLINE_BYTES + 4));
    let mut index = 0;
    while index < chars.len() {
        let char = chars[index];
        let next = index + 1;
        let skip_to = if char == ESC {
            match next < chars.len() {
                true => {
                    // C0 controls between ESC and its final byte do not change the sequence type.
                    let mut intro = next;
                    while intro < chars.len()
                        && chars[intro].is_control()
                        && chars[intro] != ESC
                        && !CANCEL.contains(&chars[intro])
                    {
                        intro += 1;
                    }
                    if intro >= chars.len() {
                        return truncate_utf8(kept, MAX_HEADLINE_BYTES);
                    }
                    if CANCEL.contains(&chars[intro]) {
                        index = intro + 1;
                        continue;
                    }
                    index = intro;
                    match introducer_after_esc(chars[index]) {
                        Introducer::Csi => skip_csi(&chars, index + 1),
                        Introducer::Osc => skip_string(&chars, index + 1, true, true),
                        Introducer::String => skip_string(&chars, index + 1, false, false),
                        Introducer::Other => skip_esc_sequence(&chars, index),
                    }
                }
                false => next,
            }
        } else if char == ST {
            next
        } else if is_c1(char) {
            match introducer_c1(char) {
                Introducer::Csi => skip_csi(&chars, next),
                Introducer::Osc => skip_string(&chars, next, true, true),
                Introducer::String => skip_string(&chars, next, false, false),
                // Every other C1 code is a complete control function on its own.
                Introducer::Other => next,
            }
        } else {
            if !is_general_category_removed(char) {
                kept.push(char);
            }
            next
        };
        index = skip_to;
    }
    truncate_utf8(kept, MAX_HEADLINE_BYTES)
}

fn truncate_utf8(text: String, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csi_sequences_are_removed_whole() {
        assert_eq!(sanitise_headline("a\u{1b}[31mred\u{1b}[0mb"), "aredb");
        assert_eq!(sanitise_headline("a\u{1b}[0"), "a");
        assert_eq!(sanitise_headline("a\u{1b}["), "a");
    }

    #[test]
    fn osc_and_string_sequences_follow_their_own_terminators() {
        assert_eq!(
            sanitise_headline("a\u{1b}]8;;https://x\u{7}link\u{1b}]8;;\u{1b}\\b"),
            "alinkb"
        );
        assert_eq!(sanitise_headline("a\u{1b}P+q\u{1b}\\b"), "ab");
        assert_eq!(sanitise_headline("a\u{1b}P+q\u{7}b"), "a");
        assert_eq!(sanitise_headline("a\u{1b}_hidden"), "a");
    }

    #[test]
    fn esc_fe_and_nf_sequences_are_consumed_with_their_suffix() {
        assert_eq!(sanitise_headline("a\u{1b}cb"), "ab");
        assert_eq!(sanitise_headline("a\u{1b}(Bb"), "ab");
        assert_eq!(sanitise_headline("a\u{1b} b"), "a");
        assert_eq!(sanitise_headline("a\u{1b}"), "a");
    }

    #[test]
    fn c1_forms_are_handled_like_their_7_bit_forms() {
        assert_eq!(sanitise_headline("a\u{9b}31mb"), "ab");
        assert_eq!(sanitise_headline("a\u{9d}8;;x\u{9c}b"), "ab");
        assert_eq!(sanitise_headline("a\u{90}+q\u{9c}b"), "ab");
        assert_eq!(sanitise_headline("a\u{9c}b"), "ab");
    }

    #[test]
    fn cancellation_characters_abort_a_sequence_in_progress() {
        assert_eq!(sanitise_headline("a\u{1b}[31\u{18}hello"), "ahello");
        assert_eq!(sanitise_headline("a\u{1b}[31\u{1a}hello"), "ahello");
        assert_eq!(sanitise_headline("a\u{1b}]0;x\u{18}hello"), "ahello");
    }

    #[test]
    fn embedded_c0_controls_do_not_end_an_esc_sequence() {
        assert_eq!(sanitise_headline("a\u{1b}\u{7}cb"), "ab");
        assert_eq!(sanitise_headline("a\u{1b}(\u{8}Bb"), "ab");
        assert_eq!(sanitise_headline("a\u{1b}\u{7}\u{1b}[31mb"), "ab");
    }

    #[test]
    fn an_embedded_esc_aborts_a_sequence_and_starts_a_new_one() {
        assert_eq!(sanitise_headline("a\u{1b}[31\u{1b}[2Jb"), "ab");
        assert_eq!(sanitise_headline("a\u{1b}]0;x\u{1b}[2Jb"), "ab");
        assert_eq!(sanitise_headline("a\u{1b}[31\u{1b}"), "a");
        assert_eq!(sanitise_headline("a\u{1b}]0;x\u{1b}"), "a");
    }

    #[test]
    fn c0_controls_between_esc_and_its_final_byte_do_not_change_the_sequence() {
        assert_eq!(sanitise_headline("a\u{1b}\u{7}[31mred\u{1b}[0mb"), "aredb");
        assert_eq!(sanitise_headline("a\u{1b}\u{8}]8;;x\u{7}b"), "ab");
        // CAN aborts the sequence; what follows is ordinary text.
        assert_eq!(sanitise_headline("a\u{1b}\u{18}[31mb"), "a[31mb");
    }

    #[test]
    fn string_payload_ends_only_with_st() {
        assert_eq!(
            sanitise_headline("a\u{1b}Xhidden\u{1b}cPAYLOAD\u{1b}\\b"),
            "ab"
        );
        assert_eq!(sanitise_headline("a\u{9d}title\u{1b}[2Jb"), "ab");
    }

    #[test]
    fn remaining_control_and_separator_characters_are_removed() {
        assert_eq!(
            sanitise_headline("a\u{0}b\u{7f}c\u{85}d\u{2028}e\u{2029}f"),
            "abcdef"
        );
        assert_eq!(sanitise_headline("line\nbreak\ttab"), "linebreaktab");
    }

    #[test]
    fn truncation_never_splits_a_code_point() {
        let text = format!("{}x", "é".repeat(MAX_HEADLINE_BYTES / 2));
        let sanitised = sanitise_headline(&text);
        assert_eq!(sanitised.len(), MAX_HEADLINE_BYTES);
        assert_eq!(sanitised, "é".repeat(MAX_HEADLINE_BYTES / 2));
        let short = sanitise_headline(&"é".repeat(MAX_HEADLINE_BYTES / 2 - 1));
        assert_eq!(short.len(), MAX_HEADLINE_BYTES - 2);
    }

    #[test]
    fn sanitisation_is_idempotent() {
        for raw in [
            "plain",
            "\u{1b}[31mx\u{1b}[0m",
            "a\u{1b}]0;title\u{7}b\u{2028}",
            "\u{1b}",
            &"é".repeat(400),
        ] {
            let once = sanitise_headline(raw);
            assert_eq!(sanitise_headline(&once), once, "{raw:?}");
        }
    }
}
