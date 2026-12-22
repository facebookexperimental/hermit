/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::BTreeSet;
use std::path::PathBuf;

fn source(relative: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(relative);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("could not read {}: {error}", path.display()))
}

/// One lexed token of a dispatch source: comments removed,
/// string/char literals blanked to a single placeholder so
/// braces inside them cannot move structure.
fn lex_dispatch(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let c = bytes[i] as char;
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        // Line comment.
        if c == '/' && bytes.get(i + 1) == Some(&b'/') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block comment (nested, as Rust allows).
        if c == '/' && bytes.get(i + 1) == Some(&b'*') {
            let mut depth = 1usize;
            i += 2;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            assert!(depth == 0, "unterminated block comment in dispatch source");
            continue;
        }
        // Raw string r#"..."# (any hash count).
        if c == 'r' && (bytes.get(i + 1) == Some(&b'"') || bytes.get(i + 1) == Some(&b'#')) {
            let hashes = bytes[i + 1..].iter().take_while(|b| **b == b'#').count();
            if bytes.get(i + 1 + hashes) == Some(&b'"') {
                let closer: Vec<u8> = std::iter::once(b'"')
                    .chain(std::iter::repeat_n(b'#', hashes))
                    .collect();
                let start = i + 1 + hashes + 1;
                let mut j = start;
                let mut closed = false;
                while j + closer.len() <= bytes.len() {
                    if bytes[j..j + closer.len()] == closer[..] {
                        closed = true;
                        break;
                    }
                    j += 1;
                }
                assert!(closed, "unterminated raw string in dispatch source");
                tokens.push(text[i..j + closer.len()].to_owned());
                i = j + closer.len();
                continue;
            }
        }
        // String or char literal.
        if c == '"' || c == '\'' {
            // A lifetime ('a) is an identifier-like token, not
            // a char literal: keep it as punctuation + ident.
            if c == '\''
                && bytes
                    .get(i + 1)
                    .is_some_and(|b| (*b as char).is_ascii_alphabetic() || *b == b'_')
                && bytes.get(i + 2) != Some(&b'\'')
            {
                tokens.push("'".to_owned());
                i += 1;
                continue;
            }
            let quote = bytes[i];
            let literal_start = i;
            i += 1;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == quote {
                    closed = true;
                    i += 1;
                    break;
                }
                i += 1;
            }
            assert!(closed, "unterminated literal in dispatch source");
            tokens.push(text[literal_start..i].to_owned());
            continue;
        }
        if c.is_ascii_alphabetic() || c == '_' {
            let start = i;
            while i < bytes.len()
                && ((bytes[i] as char).is_ascii_alphanumeric() || bytes[i] == b'_')
            {
                i += 1;
            }
            tokens.push(text[start..i].to_owned());
            continue;
        }
        if c.is_ascii_digit() {
            let start = i;
            while i < bytes.len()
                && ((bytes[i] as char).is_ascii_alphanumeric() || bytes[i] == b'_')
            {
                i += 1;
            }
            tokens.push(text[start..i].to_owned());
            continue;
        }
        // Two-character operators the parser distinguishes.
        if c == '=' && bytes.get(i + 1) == Some(&b'>') {
            tokens.push("=>".to_owned());
            i += 2;
            continue;
        }
        if c == ':' && bytes.get(i + 1) == Some(&b':') {
            tokens.push("::".to_owned());
            i += 2;
            continue;
        }
        tokens.push(c.to_string());
        i += 1;
    }
    tokens
}

/// The exact value of a cfg string literal token, normal or
/// raw. Escapes and other literal forms are unsupported here
/// and fail by name rather than being approximated.
fn cfg_string_value(token: &str) -> &str {
    if let Some(value) = token
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    {
        assert!(
            !value.contains('\\') && !value.contains('"'),
            "unsupported escaped cfg string literal in dispatch guard: {token}"
        );
        return value;
    }
    if let Some(rest) = token.strip_prefix('r') {
        let hashes = rest.bytes().take_while(|byte| *byte == b'#').count();
        let mut closer = String::from("\"");
        closer.extend(std::iter::repeat_n('#', hashes));
        if rest[hashes..].starts_with('"') && token.ends_with(&closer) {
            return &token[1 + hashes + 1..token.len() - closer.len()];
        }
    }
    panic!("unsupported cfg string literal in dispatch guard: {token}")
}

/// Evaluates one cfg predicate token list for this build.
/// Unknown or malformed predicates fail the guard by name:
/// assumed coverage is exactly what this test exists to deny.
fn cfg_tokens_active(tokens: &[String]) -> bool {
    fn eval(tokens: &[String]) -> bool {
        assert!(!tokens.is_empty(), "malformed cfg predicate");
        if tokens[0] == "all" || tokens[0] == "any" {
            assert!(
                tokens.get(1).is_some_and(|t| t == "(") && tokens.last().is_some_and(|t| t == ")"),
                "malformed cfg({}) predicate",
                tokens[0]
            );
            let inner = &tokens[2..tokens.len() - 1];
            let mut parts: Vec<&[String]> = Vec::new();
            let mut depth = 0usize;
            let mut start = 0usize;
            for (index, token) in inner.iter().enumerate() {
                match token.as_str() {
                    "(" | "[" | "{" => depth += 1,
                    ")" | "]" | "}" => depth = depth.saturating_sub(1),
                    "," if depth == 0 => {
                        parts.push(&inner[start..index]);
                        start = index + 1;
                    }
                    _ => {}
                }
            }
            if start < inner.len() {
                parts.push(&inner[start..]);
            }
            return if tokens[0] == "any" {
                parts.iter().any(|part| eval(part))
            } else {
                parts.iter().all(|part| eval(part))
            };
        }
        if tokens[0] == "not" {
            assert!(
                tokens.get(1).is_some_and(|t| t == "(") && tokens.last().is_some_and(|t| t == ")"),
                "malformed cfg(not) predicate"
            );
            return !eval(&tokens[2..tokens.len() - 1]);
        }
        if tokens.len() == 3 && tokens[1] == "=" {
            let value = cfg_string_value(&tokens[2]);
            return match tokens[0].as_str() {
                "target_arch" => value == std::env::consts::ARCH,
                "target_os" => value == std::env::consts::OS,
                other => panic!("unsupported cfg key {other} in dispatch guard"),
            };
        }
        if tokens.len() == 1 {
            return match tokens[0].as_str() {
                "true" => true,
                "false" => false,
                // In particular `test`: production membership is
                // what is being proved, and a test-only arm is
                // absent there. It is unsupported, not active.
                other => panic!("unsupported cfg predicate {other} in dispatch guard"),
            };
        }
        panic!("malformed cfg predicate in dispatch guard: {tokens:?}");
    }
    eval(tokens)
}

/// The typed variants and raw sysnos named by *unconditional*
/// arm patterns of the dispatch match that this build's
/// production configuration compiles. Each arm is parsed as
/// attributes, a balanced pattern up to its structural arrow,
/// then a balanced body. A guarded arm is buffered and only
/// discarded when its guard is seen, so it cannot establish
/// coverage alone; body tokens never count, whatever commas
/// their nested groups contain. Anything this restricted
/// parser cannot prove (unknown cfg, `cfg(test)`, cfg_attr, a
/// macro in pattern position, unbalanced groups, or a
/// block-like body it does not model) fails by name instead
/// of approximating coverage.
fn dispatch_tokens(source_text: &str) -> BTreeSet<String> {
    fn update_delimiters(stack: &mut Vec<&'static str>, token: &str) {
        match token {
            "(" => stack.push(")"),
            "[" => stack.push("]"),
            "{" => stack.push("}"),
            ")" | "]" | "}" => {
                assert_eq!(
                    stack.pop(),
                    Some(token),
                    "unbalanced delimiter in dispatch guard"
                );
            }
            _ => {}
        }
    }

    let tokens = lex_dispatch(source_text);
    let start = tokens
        .windows(4)
        .position(|window| {
            window == ["fn", "handle_syscall_event", "(", ")"]
                || window[0..2] == ["fn", "handle_syscall_event"]
        })
        .expect("dispatch fn");
    let match_at = tokens[start..]
        .windows(2)
        .position(|window| window == ["match", "syscall"])
        .map(|at| start + at)
        .expect("dispatch match");
    let mut i = match_at
        + tokens[match_at..]
            .iter()
            .position(|token| token == "{")
            .expect("dispatch match body")
        + 1;
    let mut out = BTreeSet::new();

    loop {
        assert!(i < tokens.len(), "unterminated dispatch match in guard");
        if tokens[i] == "," {
            i += 1;
            continue;
        }
        if tokens[i] == "}" {
            break;
        }

        // Attributes on this arm accumulate and conjoin.
        let mut arm_active = true;
        while tokens.get(i).is_some_and(|token| token == "#") {
            assert!(
                tokens.get(i + 1).is_some_and(|t| t == "["),
                "malformed attribute in dispatch guard"
            );
            let mut j = i + 2;
            let mut bracket_depth = 1usize;
            let mut group: Vec<String> = Vec::new();
            while j < tokens.len() && bracket_depth > 0 {
                match tokens[j].as_str() {
                    "[" => bracket_depth += 1,
                    "]" => bracket_depth -= 1,
                    _ => {}
                }
                if bracket_depth > 0 {
                    group.push(tokens[j].clone());
                }
                j += 1;
            }
            assert!(bracket_depth == 0, "unbalanced attribute in dispatch guard");
            if group.first().is_some_and(|t| t == "cfg") {
                assert!(
                    group.get(1).is_some_and(|t| t == "(")
                        && group.last().is_some_and(|t| t == ")"),
                    "malformed cfg attribute in dispatch guard"
                );
                arm_active &= cfg_tokens_active(&group[2..group.len() - 1]);
            } else if group.first().is_some_and(|t| t == "cfg_attr") {
                panic!("unsupported cfg_attr in dispatch guard: {group:?}");
            }
            i = j;
        }

        // Pattern header, up to the structural arrow outside
        // every balanced group. Tokens are provisional until
        // the arrow proves there was no guard.
        let mut arm_tokens = BTreeSet::new();
        let mut guarded = false;
        let mut delimiters: Vec<&'static str> = Vec::new();
        let mut saw_arrow = false;
        while i < tokens.len() {
            let token = &tokens[i];
            if delimiters.is_empty() && token == "=>" {
                i += 1;
                saw_arrow = true;
                break;
            }
            if delimiters.is_empty() && token == "}" {
                panic!("dispatch arm without => in dispatch guard");
            }
            if delimiters.is_empty() && token == "if" && !guarded {
                guarded = true;
                i += 1;
                continue;
            }
            if !guarded && arm_active {
                if token == "Syscall"
                    && tokens.get(i + 1).is_some_and(|t| t == "::")
                    && let Some(variant) = tokens.get(i + 2)
                {
                    arm_tokens.insert(format!("variant:{variant}"));
                }
                if token == "Sysno"
                    && tokens.get(i + 1).is_some_and(|t| t == "::")
                    && let Some(sysno) = tokens.get(i + 2)
                {
                    arm_tokens.insert(format!("sysno:{sysno}"));
                }
                if tokens.get(i + 1).is_some_and(|t| t == "!") {
                    panic!("unsupported macro {token}! in dispatch pattern");
                }
            }
            update_delimiters(&mut delimiters, token);
            i += 1;
        }
        assert!(saw_arrow, "dispatch arm without => in dispatch guard");
        assert!(
            delimiters.is_empty(),
            "unbalanced dispatch pattern in guard"
        );
        if arm_active && !guarded {
            out.extend(arm_tokens);
        }

        // Arm body. A block body ends at its balanced close
        // (an optional comma is consumed at the loop head);
        // an expression body ends at a comma outside every
        // balanced group, or at the match's close. Body tokens
        // are never inspected for membership.
        assert!(i < tokens.len(), "dispatch arm without body in guard");
        let mut consume_expression = false;
        if tokens[i] == "{" {
            let mut delimiters: Vec<&'static str> = Vec::new();
            loop {
                assert!(i < tokens.len(), "unterminated dispatch arm body in guard");
                let token = tokens[i].clone();
                update_delimiters(&mut delimiters, &token);
                i += 1;
                if delimiters.is_empty() {
                    break;
                }
            }
            match tokens.get(i).map(String::as_str) {
                Some(".") | Some("?") => consume_expression = true,
                Some("[") | Some("(") | Some("as") => {
                    panic!(
                        "unsupported suffix after block-bodied dispatch arm in guard: {:?}",
                        tokens.get(i)
                    );
                }
                _ => {}
            }
        } else if matches!(
            tokens[i].as_str(),
            "if" | "match" | "unsafe" | "loop" | "while" | "for"
        ) {
            panic!(
                "unsupported block-like dispatch arm body in guard: {}",
                tokens[i]
            );
        } else {
            consume_expression = true;
        }
        if consume_expression {
            let mut delimiters: Vec<&'static str> = Vec::new();
            while i < tokens.len() {
                let token = &tokens[i];
                if delimiters.is_empty() && token == "," {
                    i += 1;
                    break;
                }
                if delimiters.is_empty() && token == "}" {
                    break;
                }
                update_delimiters(&mut delimiters, token);
                i += 1;
            }
            assert!(
                delimiters.is_empty(),
                "unbalanced dispatch arm body in guard"
            );
        }
    }
    out
}

/// Whether `tokens` name an active arm for `sysno`. Consult
/// the compiled syscall table first: if `from_raw` yields a
/// typed variant, only that typed arm can be reached, and a
/// raw `Other(Sysno::…)` pattern is impossible coverage; a
/// raw name counts only where the compiled result is `Other`.
fn covers(tokens: &BTreeSet<String>, sysno: reverie::syscalls::Sysno) -> bool {
    use reverie::syscalls::SyscallArgs;
    let syscall = reverie::syscalls::Syscall::from_raw(sysno, SyscallArgs::new(0, 0, 0, 0, 0, 0));
    let debug = format!("{syscall:?}");
    let variant = debug
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .next()
        .unwrap_or_default();
    if variant == "Other" {
        tokens.contains(&format!("sysno:{sysno:?}"))
    } else {
        tokens.contains(&format!("variant:{variant}"))
    }
}

/// The complete 6805 slice-5 agreement check over two actual
/// dispatch sources. Extracted so the seat mutants below run
/// mutated *actual* sources through this same wired checker,
/// not a synthetic parser-only window.
fn assert_dispatches_agree(recorder_source: &str, replayer_source: &str) {
    let subscribed: Vec<_> = hermit_record_format::subscriptions::record_and_replay()
        .iter_syscalls()
        .collect();
    assert!(
        subscribed.len() > 100,
        "subscription enumeration found only {}",
        subscribed.len()
    );
    let recorder = dispatch_tokens(recorder_source);
    let replayer = dispatch_tokens(replayer_source);
    assert!(
        recorder.len() > 100 && replayer.len() > 100,
        "dispatch token parse found {} / {}",
        recorder.len(),
        replayer.len()
    );
    assert_eq!(
        recorder, replayer,
        "recorder and replayer dispatch sets drifted"
    );
    let missing: Vec<_> = subscribed
        .iter()
        .filter(|sysno| !covers(&recorder, **sysno))
        .collect();
    assert!(
        missing.is_empty(),
        "subscribed syscalls with no active dispatch arm: {missing:?}"
    );
}

/// 6805 slice 5 detector: every subscribed syscall must have an
/// active dispatch arm in BOTH tools, and the two arm sets must
/// agree. The subscribed set comes from the compiled
/// subscription, not from parsing its source. Syscalls outside
/// the subscription still reach the tools by Detcore forwarding
/// and take the live-injection fallthrough; this test guards
/// only the subscribed set replay answers from the recording.
#[test]
fn subscription_and_both_dispatches_agree() {
    assert_dispatches_agree(
        &source("src/recorder.rs"),
        &source("../hermit-replay/src/replayer.rs"),
    );
}

fn replace_once(source_text: &str, from: &str, to: &str) -> String {
    let mutated = source_text.replacen(from, to, 1);
    assert_ne!(mutated, source_text, "mutant anchor not found: {from}");
    mutated
}

/// Astra/Claude round-3 M1(a): a guard cannot establish the
/// coverage its pattern names. Mutating the actual replayer
/// Read arm to `if false` must fail the complete checker.
#[test]
#[should_panic(expected = "dispatch sets drifted")]
fn dispatch_guard_rejects_a_guarded_actual_arm() {
    let replayer = replace_once(
        &source("../hermit-replay/src/replayer.rs"),
        "Syscall::Read(syscall) =>",
        "Syscall::Read(syscall) if false =>",
    );
    assert_dispatches_agree(&source("src/recorder.rs"), &replayer);
}

/// Claude round-3 M1(a), the concrete fallback case: deleting
/// the replayer's unguarded Fcntl arm leaves only guarded
/// Fcntl arms there, which must not count as coverage.
#[test]
#[should_panic(expected = "dispatch sets drifted")]
fn dispatch_guard_rejects_guarded_fcntl_without_fallback() {
    let replayer = replace_once(
        &source("../hermit-replay/src/replayer.rs"),
        "Syscall::Fcntl(_) => self.handle_simple(guest, syscall).await,\n",
        "",
    );
    assert_dispatches_agree(&source("src/recorder.rs"), &replayer);
}

/// Astra round-4 finding 2: replacing Read in both actual
/// dispatches with an impossible `Other(Sysno::read, _)` arm
/// must not count, because the compiled table maps an
/// ordinary read to the typed `Read` variant.
#[test]
#[should_panic(expected = "subscribed syscalls with no active dispatch arm")]
fn dispatch_guard_rejects_an_impossible_raw_arm_for_a_typed_syscall() {
    let recorder = replace_once(
        &source("src/recorder.rs"),
        "Syscall::Read(syscall) => self.handle_read(guest, syscall).await,",
        "Syscall::Other(Sysno::read, _) => self.let_through(guest, syscall).await,",
    );
    let replayer = replace_once(
        &source("../hermit-replay/src/replayer.rs"),
        "Syscall::Read(syscall) => Ok(self.handle_read(guest, syscall).await?),",
        "Syscall::Other(Sysno::read, _) => self.let_through(guest, syscall).await,",
    );
    assert_dispatches_agree(&recorder, &replayer);
}

/// Astra round-3 finding 5 / Claude M1(c): deleting Read from
/// both actual dispatches while mentioning it after commas in
/// a Brk arm body must still report Read missing.
#[test]
#[should_panic(expected = "subscribed syscalls with no active dispatch arm")]
fn dispatch_guard_ignores_body_tokens_after_argument_commas() {
    let body = "Syscall::Brk(_) => self.let_through(guest, std::iter::once(syscall).chain(std::iter::once(Syscall::Read(syscalls::Read::new()))).next().unwrap()).await,";
    let recorder = replace_once(
        &source("src/recorder.rs"),
        "Syscall::Read(syscall) => self.handle_read(guest, syscall).await,\n",
        "",
    );
    let recorder = replace_once(
        &recorder,
        "Syscall::Brk(_) => self.let_through(guest, syscall).await,",
        body,
    );
    let replayer = replace_once(
        &source("../hermit-replay/src/replayer.rs"),
        "Syscall::Read(syscall) => Ok(self.handle_read(guest, syscall).await?),\n",
        "",
    );
    let replayer = replace_once(
        &replayer,
        "Syscall::Brk(_) => self.let_through(guest, syscall).await,",
        body,
    );
    assert_dispatches_agree(&recorder, &replayer);
}

/// Astra round-3 finding 5: a raw-string cfg value means the
/// same string as a normal literal. Disabling Read in both
/// actual dispatches with one must report it missing.
#[test]
#[should_panic(expected = "subscribed syscalls with no active dispatch arm")]
fn dispatch_guard_evaluates_raw_string_cfg_values() {
    let attribute = format!(
        "#[cfg(not(target_arch = r#\"{}\"#))]\n            ",
        std::env::consts::ARCH
    );
    let recorder = replace_once(
        &source("src/recorder.rs"),
        "Syscall::Read(syscall) =>",
        &format!("{attribute}Syscall::Read(syscall) =>"),
    );
    let replayer = replace_once(
        &source("../hermit-replay/src/replayer.rs"),
        "Syscall::Read(syscall) =>",
        &format!("{attribute}Syscall::Read(syscall) =>"),
    );
    assert_dispatches_agree(&recorder, &replayer);
}

/// Claude round-3 M1(b): `cfg(test)` is the test build's
/// configuration, not production membership, and is refused
/// by name rather than counted active.
#[test]
#[should_panic(expected = "unsupported cfg predicate test")]
fn dispatch_guard_rejects_cfg_test_on_actual_sources() {
    let replayer = replace_once(
        &source("../hermit-replay/src/replayer.rs"),
        "Syscall::Read(syscall) =>",
        "#[cfg(test)]\n            Syscall::Read(syscall) =>",
    );
    assert_dispatches_agree(&source("src/recorder.rs"), &replayer);
}

/// The B6 mutants: a commented-out arm and a `#[cfg(any())]`
/// arm must not count as dispatch coverage.
#[test]
fn commented_and_cfg_disabled_arms_do_not_count() {
    let window = "async fn handle_syscall_event() {\n\
        let _mention = matches!(x, Syscall::Read(_));\n\
        match syscall {\n\
        Syscall::Brk(_) => self.let_through(guest, [syscall, Syscall::Read(Read::new())][0]),\n\
        Syscall::Fcntl(_) if false => 9,\n\
        Syscall::Write(_) => 1,\n\
        // Syscall::Read(_) => 2,\n\
        #[cfg(any())]\n\
        Syscall::Openat(_) => 3,\n\
        #[cfg(not(all()))]\n\
        Syscall::Mmap(_) => 4,\n\
        #[cfg(target_arch = \"aarch64\")]\n\
        Syscall::Fstat(_) => 5,\n\
        Syscall::Close(_) => {\n\
            let _body_token = Syscall::Fork;\n\
            6\n\
        }\n\
        Syscall::Other(Sysno::close_range, _) => 7,\n\
        _ => 8,\n\
        } }\n\
        async fn handle_post_exec() {}";
    let tokens = dispatch_tokens(window);
    assert!(tokens.contains("variant:Write"), "{tokens:?}");
    assert!(tokens.contains("variant:Close"), "{tokens:?}");
    assert!(tokens.contains("sysno:close_range"), "{tokens:?}");
    assert!(
        !tokens.contains("variant:Read"),
        "a commented, matches!-mentioned or body-mentioned arm counted: {tokens:?}"
    );
    assert!(
        !tokens.contains("variant:Fcntl"),
        "a guarded arm counted as unconditional coverage: {tokens:?}"
    );
    assert!(
        !tokens.contains("variant:Openat"),
        "a cfg(any()) arm counted: {tokens:?}"
    );
    assert!(
        !tokens.contains("variant:Mmap"),
        "a cfg(not(all())) arm counted: {tokens:?}"
    );
    if std::env::consts::ARCH != "aarch64" {
        assert!(
            !tokens.contains("variant:Fstat"),
            "an other-arch arm counted: {tokens:?}"
        );
    }
    assert!(
        !tokens.contains("variant:Fork"),
        "an arm-body token counted as an arm: {tokens:?}"
    );
}
