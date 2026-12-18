//! Secret masking shared by the AGY and Codex live progress surfaces.

fn is_sensitive_key_name(key: &str) -> bool {
    let lower = key
        .trim_matches(|c: char| matches!(c, '-' | '"' | '\'' | ' ' | '\t'))
        .to_ascii_lowercase();
    if matches!(
        lower.replace('-', "_").as_str(),
        "max_tokens"
            | "input_tokens"
            | "output_tokens"
            | "thought_tokens"
            | "thinking_tokens"
            | "total_tokens"
            | "prompt_tokens"
            | "completion_tokens"
            | "cache_tokens"
            | "cached_tokens"
            | "context_tokens"
            | "reasoning_tokens"
            | "num_tokens"
            | "token_limit"
            | "token_count"
            | "tokens_used"
            | "tokens_per_second"
    ) {
        return false;
    }
    [
        "token",
        "secret",
        "password",
        "passwd",
        "pwd",
        "apikey",
        "api_key",
        "api-key",
        "access_key",
        "access-key",
        "private_key",
        "private-key",
        "client_secret",
        "client-secret",
        "cookie",
        "set-cookie",
        "credential",
        "session_id",
        "session-id",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
        || matches!(
            lower.as_str(),
            "auth"
                | "authorization"
                | "proxy-authorization"
                | "x-api-key"
                | "x-auth-token"
                | "bearer"
                | "sig"
                | "signature"
        )
}

fn is_cookie_header(key: &str) -> bool {
    let lower = key.trim().to_ascii_lowercase();
    matches!(lower.as_str(), "cookie" | "set-cookie")
}

fn is_authorization_header(key: &str) -> bool {
    let lower = key.trim().to_ascii_lowercase();
    matches!(lower.as_str(), "authorization" | "proxy-authorization")
}

fn is_auth_scheme(token: &str) -> bool {
    matches!(
        token.to_ascii_lowercase().as_str(),
        "bearer"
            | "basic"
            | "token"
            | "bot"
            | "digest"
            | "apikey"
            | "api-key"
            | "oauth"
            | "mac"
            | "negotiate"
            | "ntlm"
            | "aws4-hmac-sha256"
    )
}

/// CLI flags that unconditionally take a secret value as the next argument.
/// Context-dependent short flags (`-p`, `-u`, `-a`) are handled by command context (H5, R3-L2).
fn is_sensitive_flag(token: &str) -> bool {
    matches!(
        token.to_ascii_lowercase().as_str(),
        "--token"
            | "--api-key"
            | "--apikey"
            | "--password"
            | "--passwd"
            | "--secret"
            | "--auth"
            | "--access-token"
            | "--client-secret"
    )
}

fn normalized_command_name(token: &str) -> String {
    let base = token
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(token)
        .trim_matches(['"', '\'']);
    base.strip_suffix(".exe")
        .or_else(|| base.strip_suffix(".EXE"))
        .unwrap_or(base)
        .to_ascii_lowercase()
}

fn is_pure_shell_operator(token: &str) -> bool {
    matches!(token, "|" | "||" | ";" | "&&" | "&" | "(")
}

fn split_trailing_shell_ops(token: &str) -> (&str, &str) {
    let core = token.trim_end_matches([';', '|']);
    let trail = &token[core.len()..];
    (core, trail)
}

fn is_password_short_p_command(cmd: &str) -> bool {
    matches!(
        cmd,
        "mysql" | "mariadb" | "mysqldump" | "sshpass" | "7z" | "7za" | "unzip" | "zip" | "net"
    )
}

fn is_http_user_flag_command(cmd: &str) -> bool {
    matches!(cmd, "curl" | "wget" | "http" | "https" | "xh" | "httpie")
}

fn is_prose_bearer_word(token: &str) -> bool {
    let cleaned = token
        .trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | ';' | ')' | '(' | ']' | '['))
        .to_ascii_lowercase();
    matches!(
        cleaned.as_str(),
        "token"
            | "tokens"
            | "auth"
            | "authentication"
            | "authorization"
            | "header"
            | "headers"
            | "guide"
            | "tutorial"
            | "scheme"
            | "flow"
            | "rfc"
            | "rfc6750"
            | "spec"
            | "oauth"
            | "oauth2"
            | "oauth2.0"
            | "oauth1"
            | "oauth1.0"
            | "oidc"
            | "jwt"
            | "http"
            | "https"
            | "example"
            | "format"
            | "prefix"
    ) || cleaned.starts_with("oauth")
        || cleaned.starts_with("rfc")
}

fn looks_like_standalone_secret(raw: &str) -> bool {
    let cleaned = raw.trim_matches(|c: char| {
        matches!(
            c,
            '"' | '\'' | ',' | ';' | ')' | '(' | ']' | '[' | '}' | '{'
        )
    });
    if (cleaned.starts_with("sk-") && cleaned.len() >= 16)
        || (cleaned.starts_with("ghp_") && cleaned.len() >= 16)
        || (cleaned.starts_with("gho_") && cleaned.len() >= 16)
        || (cleaned.starts_with("ghu_") && cleaned.len() >= 16)
        || (cleaned.starts_with("ghs_") && cleaned.len() >= 16)
        || (cleaned.starts_with("ghr_") && cleaned.len() >= 16)
        || (cleaned.starts_with("github_pat_") && cleaned.len() >= 16)
        || (cleaned.starts_with("AIza") && cleaned.len() >= 20)
        || (cleaned.starts_with("xox") && cleaned.len() >= 16)
        || (cleaned.starts_with("glpat-") && cleaned.len() >= 16)
        || (cleaned.starts_with("npm_") && cleaned.len() >= 16)
        || (cleaned.starts_with("AKIA")
            && cleaned.len() == 20
            && cleaned.bytes().all(|b| b.is_ascii_alphanumeric()))
    {
        return true;
    }
    // JWT (`eyJ... . ... . ...`) or Discord bot token (24+.6.27+).
    let mut parts = cleaned.split('.');
    if let (Some(p1), Some(p2), Some(p3), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    {
        let b64_like = |s: &str| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'='))
        };
        if b64_like(p1) && b64_like(p2) && b64_like(p3) {
            if p1.starts_with("eyJ") && p1.len() >= 8 && p2.len() >= 8 && p3.len() >= 8 {
                return true;
            }
            if p1.len() >= 24 && p2.len() == 6 && p3.len() >= 27 {
                return true;
            }
        }
    }
    false
}

fn looks_like_partial_secret_prefix(raw: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "sk-",
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "github_pat_",
        "AIza",
        "xox",
        "glpat-",
        "npm_",
        "AKIA",
        "eyJ",
        "-----",
    ];
    let cleaned = raw.trim_start_matches(['"', '\'', '(', '[', '{', '=']);
    if cleaned.is_empty() || cleaned.contains("[REDACTED") {
        return false;
    }
    if PREFIXES.iter().any(|prefix| cleaned.starts_with(prefix)) {
        return true;
    }
    // Hold back partial Discord/JWT token segments containing a dot and long base64 prefix.
    if let Some((first, rest)) = cleaned.split_once('.')
        && first.len() >= 20
        && !rest.is_empty()
        && first
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'='))
    {
        return true;
    }
    false
}

fn redact_pem_blocks(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(begin_pos) = rest.find("-----BEGIN ") {
        out.push_str(&rest[..begin_pos]);
        let after_begin = &rest[begin_pos..];
        if let Some(end_marker) = after_begin.find("-----END ") {
            let tail = &after_begin[end_marker..];
            let block_end = tail
                .find("-----")
                .and_then(|first| {
                    tail[first + 5..]
                        .find("-----")
                        .map(|second| first + 5 + second + 5)
                })
                .map_or(after_begin.len(), |offset| end_marker + offset);
            out.push_str("[REDACTED_KEY]");
            rest = &after_begin[block_end..];
        } else {
            out.push_str("[REDACTED_KEY]");
            return out;
        }
    }
    out.push_str(rest);
    out
}

fn redact_query_params(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for (idx, part) in segment.split('&').enumerate() {
        if idx > 0 {
            out.push('&');
        }
        if let Some((key, val)) = part.split_once('=')
            && !val.is_empty()
            && (is_sensitive_key_name(key)
                || key.eq_ignore_ascii_case("key")
                || key.eq_ignore_ascii_case("code"))
        {
            out.push_str(key);
            out.push_str("=[REDACTED]");
        } else {
            out.push_str(part);
        }
    }
    out
}

fn redact_url_credentials_and_queries(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(scheme_pos) = rest.find("://") {
        let after_scheme = &rest[scheme_pos + 3..];
        let url_end = after_scheme
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '"' | '\'' | ')' | '>' | ']' | ',' | ';' | '`')
            })
            .unwrap_or(after_scheme.len());
        let url_body = &after_scheme[..url_end];
        out.push_str(&rest[..scheme_pos + 3]);

        // Split authority from path/query/fragment.
        let auth_end = url_body.find(['/', '?', '#']).unwrap_or(url_body.len());
        let authority = &url_body[..auth_end];
        if let Some(at_pos) = authority.rfind('@') {
            out.push_str("[REDACTED]@");
            out.push_str(&authority[at_pos + 1..]);
        } else {
            out.push_str(authority);
        }
        let remainder = &url_body[auth_end..];
        if let Some(q_pos) = remainder.find(['?', '#']) {
            out.push_str(&remainder[..=q_pos]);
            let q_and_frag = &remainder[q_pos + 1..];
            if let Some(f_pos) = q_and_frag.find('#') {
                out.push_str(&redact_query_params(&q_and_frag[..f_pos]));
                out.push('#');
                out.push_str(&redact_query_params(&q_and_frag[f_pos + 1..]));
            } else {
                out.push_str(&redact_query_params(q_and_frag));
            }
        } else {
            out.push_str(remainder);
        }
        rest = &after_scheme[url_end..];
    }
    out.push_str(rest);
    out
}

fn consume_value_span(slice: &str) -> usize {
    let bytes = slice.as_bytes();
    if bytes.is_empty() {
        return 0;
    }
    if matches!(bytes[0], b'"' | b'\'') {
        let quote = bytes[0];
        let mut idx = 1;
        while idx < bytes.len() {
            if bytes[idx] == b'\\' && idx + 1 < bytes.len() {
                idx += 2;
                continue;
            }
            if bytes[idx] == quote {
                return idx + 1;
            }
            idx += 1;
        }
        return bytes.len();
    }
    slice
        .find(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '}' | ']' | ')' | '&' | '|'))
        .unwrap_or(slice.len())
}

/// Structurally scans JSON `"key": value` pairs anywhere in `input`, including
/// compact whitespace-free objects such as `{"ok":1,"token":"FAKEVALUE"}` (H5).
fn redact_json_fields(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'"' {
            let span = consume_value_span(&input[idx..]);
            let inner_end = if span >= 2 && bytes[idx + span - 1] == b'"' {
                idx + span - 1
            } else {
                idx + span
            };
            let inner = &input[idx + 1..inner_end];
            let after_quote = &input[idx + span..];
            let trimmed_after = after_quote.trim_start();
            if is_sensitive_key_name(inner) && trimmed_after.starts_with(':') {
                let colon_offset = after_quote.len() - trimmed_after.len() + 1;
                let after_colon = &after_quote[colon_offset..];
                let ws_after_colon = after_colon.len() - after_colon.trim_start().len();
                let val_len = consume_value_span(&after_colon[ws_after_colon..]);
                out.push_str(&input[idx..idx + span + colon_offset + ws_after_colon]);
                out.push_str("[REDACTED]");
                idx += span + colon_offset + ws_after_colon + val_len;
                continue;
            }
            out.push_str(&input[idx..idx + span]);
            idx += span;
            continue;
        }
        let ch = input[idx..].chars().next().expect("valid char boundary");
        out.push(ch);
        idx += ch.len_utf8();
    }
    out
}

fn try_redact_quoted_span(input: &str, idx: usize, depth: u8, out: &mut String) -> Option<usize> {
    let bytes = input.as_bytes();
    let ch = input[idx..].chars().next()?;
    if !matches!(ch, '"' | '\'') {
        return None;
    }
    let span = consume_value_span(&input[idx..]);
    let has_closing = span >= 2 && bytes[idx + span - 1] == bytes[idx];
    let inner_end = if has_closing {
        idx + span - 1
    } else {
        idx + span
    };
    let inner = &input[idx + 1..inner_end];
    if let Some(colon) = inner.find(':')
        && !inner[colon..].starts_with("://")
        && inner.find('=').is_none_or(|eq| colon < eq)
    {
        let header_name = inner[..colon].trim();
        if is_sensitive_key_name(header_name) {
            out.push(ch);
            out.push_str(header_name);
            out.push_str(": ");
            if !is_cookie_header(header_name) {
                let val = inner[colon + 1..].trim_start();
                if let Some((scheme, rest)) = val.split_once(char::is_whitespace)
                    && is_auth_scheme(scheme)
                    && !rest.trim().is_empty()
                {
                    out.push_str(scheme);
                    out.push(' ');
                }
            }
            out.push_str("[REDACTED]");
            if has_closing {
                out.push(ch);
            }
            return Some(idx + span);
        }
    }
    out.push(ch);
    if looks_like_standalone_secret(inner) {
        out.push_str("[REDACTED]");
    } else if depth < 2 {
        // Recursively inspect nested commands inside quotes (`sh -c 'export PASSWORD=...'`, H5).
        out.push_str(&redact_headers_and_kv(inner, depth + 1));
    } else {
        out.push_str(inner);
    }
    if has_closing {
        out.push(ch);
    }
    Some(idx + span)
}

fn header_value_end(slice: &str) -> usize {
    // Stop at newline, shell operator, or next CLI flag (` -` / ` --`).
    let mut end = slice.find(['\n', '\r']).unwrap_or(slice.len());
    let line = &slice[..end];
    for pat in [" --", " -", " &&", " ||", ";", "|"] {
        if let Some(pos) = line.find(pat) {
            end = end.min(pos);
        }
    }
    end
}

fn redact_header_value_inline(input: &str, mut next: usize, key: &str, out: &mut String) -> usize {
    let rest = &input[next..];
    let ws_len = rest.len() - rest.trim_start_matches([' ', '\t']).len();
    out.push_str(&rest[..ws_len]);
    next += ws_len;
    if next >= input.len() {
        return next;
    }
    if is_cookie_header(key) {
        // Redact the entire Cookie header value through end-of-line so multiple cookies never leak (H5).
        let line_len = input[next..]
            .find(['\n', '\r'])
            .unwrap_or(input.len() - next);
        if line_len > 0 {
            out.push_str("[REDACTED]");
            next += line_len;
        }
        return next;
    }
    let val_rest = &input[next..];
    let next_tok_len = val_rest.find(char::is_whitespace).unwrap_or(val_rest.len());
    let next_tok = &val_rest[..next_tok_len];
    if is_auth_scheme(next_tok) {
        let after_scheme_idx = next + next_tok_len;
        let after_scheme = &input[after_scheme_idx..];
        let ws2 = after_scheme.len() - after_scheme.trim_start_matches([' ', '\t']).len();
        if ws2 > 0 && after_scheme_idx + ws2 < input.len() {
            out.push_str(next_tok);
            out.push_str(&after_scheme[..ws2]);
            next = after_scheme_idx + ws2;
            let val_len = if is_authorization_header(key) {
                header_value_end(&input[next..])
            } else {
                consume_value_span(&input[next..])
            };
            if val_len > 0 {
                out.push_str("[REDACTED]");
                next += val_len;
            }
            return next;
        }
    }
    // For Authorization / Proxy-Authorization with any unrecognized scheme (e.g. `Authorization: CustomScheme SECRET`),
    // redact the full header value up to EOL / next CLI flag so credentials never leak (H5).
    let val_len = if is_authorization_header(key) {
        header_value_end(&input[next..])
    } else {
        consume_value_span(&input[next..])
    };
    if val_len > 0 {
        out.push_str("[REDACTED]");
        next += val_len;
    }
    next
}

/// Finds the next unquoted delimiter (`;`, `&`, `,`, `|`, whitespace) starting at `start` (H5).
fn find_unquoted_kv_delim(tok: &str, start: usize) -> usize {
    let bytes = tok.as_bytes();
    let mut i = start;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
        } else if matches!(b, b'"' | b'\'') {
            quote = Some(b);
        } else if matches!(b, b';' | b'&' | b',' | b'|') || b.is_ascii_whitespace() {
            return i;
        }
        i += 1;
    }
    tok.len()
}

fn redact_glued_kv_token(
    input: &str,
    idx: usize,
    tok: &str,
    cmd_name: Option<&str>,
    out: &mut String,
) -> Option<usize> {
    if !tok.contains('=') {
        return None;
    }
    let mut matched_any = false;
    let mut rendered = String::with_capacity(tok.len());
    let mut rel = 0;
    let bytes = tok.as_bytes();
    while rel < bytes.len() {
        let seg_end = find_unquoted_kv_delim(tok, rel);
        let seg = &tok[rel..seg_end];
        if let Some(eq_rel) = seg.find('=') {
            let before_eq = &seg[..eq_rel];
            let key_start = before_eq.rfind(['(', '{', '[']).map_or(0, |pos| pos + 1);
            let key = &before_eq[key_start..];
            let val_part = &seg[eq_rel + 1..];
            let is_user_eq_flag = matches!(key.to_ascii_lowercase().as_str(), "--user" | "-u")
                && (cmd_name.is_some_and(is_http_user_flag_command) || val_part.contains(':'));
            if is_sensitive_key_name(key) || is_user_eq_flag {
                let val_abs = idx + rel + eq_rel + 1;
                if val_abs < input.len()
                    && matches!(input.as_bytes()[val_abs], b'"' | b'\'')
                    && seg_end == tok.len()
                {
                    let val_len = consume_value_span(&input[val_abs..]);
                    if val_len > 0 {
                        rendered.push_str(before_eq);
                        rendered.push_str("=[REDACTED]");
                        out.push_str(&rendered);
                        return Some(val_abs + val_len);
                    }
                }
                if val_part.is_empty() {
                    rendered.push_str(seg);
                } else {
                    matched_any = true;
                    rendered.push_str(before_eq);
                    rendered.push_str("=[REDACTED]");
                }
            } else if looks_like_standalone_secret(val_part) {
                matched_any = true;
                rendered.push_str(before_eq);
                rendered.push_str("=[REDACTED]");
            } else {
                rendered.push_str(seg);
            }
        } else if looks_like_standalone_secret(seg) {
            matched_any = true;
            rendered.push_str("[REDACTED]");
        } else {
            rendered.push_str(seg);
        }
        if seg_end < tok.len() {
            rendered.push(tok[seg_end..].chars().next().expect("delimiter char"));
            rel = seg_end + 1;
        } else {
            rel = tok.len();
        }
    }
    if matched_any {
        out.push_str(&rendered);
        Some(idx + tok.len())
    } else {
        None
    }
}

fn try_redact_unquoted_header_or_kv(
    input: &str,
    idx: usize,
    tok: &str,
    cmd_name: Option<&str>,
    out: &mut String,
) -> Option<usize> {
    let tok_len = tok.len();
    if let Some(value) = tok.strip_prefix("-u")
        && !value.is_empty()
        && (cmd_name.is_some_and(is_http_user_flag_command) || value.contains(':'))
    {
        out.push_str("-u[REDACTED]");
        // A quoted attached value (`-u"alice:secret value"`) may span spaces up to its close.
        let line_end = input[idx..]
            .find(['\n', '\r'])
            .map_or(input.len(), |p| idx + p);
        return Some(find_unquoted_kv_delim(&input[..line_end], idx + 2));
    }
    // Whitespace on either side of '=' can split the assignment into three tokens.
    let eq_pos = tok.find('=');
    let key = &tok[..eq_pos.unwrap_or(tok_len)];
    if (eq_pos.is_none() || tok.ends_with('='))
        && is_sensitive_key_name(key)
        && let Some(rhs) = input[idx + key.len()..]
            .trim_start_matches([' ', '\t'])
            .strip_prefix('=')
    {
        let value = rhs.trim_start_matches([' ', '\t']);
        let start = input.len() - value.len();
        let len = consume_value_span(value);
        out.push_str(&input[idx..start]);
        if len > 0 {
            out.push_str("[REDACTED]");
        }
        return Some(start + len);
    }
    // Unquoted `Header:` followed by space + value (`Authorization: Bot ...`, `Cookie: a=1; sid=...`).
    if eq_pos.is_none()
        && let Some(key) = tok.strip_suffix(':')
        && is_sensitive_key_name(key)
    {
        out.push_str(tok);
        let next = redact_header_value_inline(input, idx + tok_len, key, out);
        return Some(next);
    }
    // `Header:Value` without space (`Authorization:Bearer FAKEVALUE`, `X-Api-Key:secret123`).
    // Only match when `:` precedes any `=` so `PASSWORD=Alpha:Beta` stays a KV pair (H5).
    if let Some(colon_pos) = tok.find(':')
        && !tok[colon_pos..].starts_with("://")
        && eq_pos.is_none_or(|eq| colon_pos < eq)
    {
        let key = &tok[..colon_pos];
        let val_start = idx + colon_pos + 1;
        if is_sensitive_key_name(key) && val_start < input.len() {
            out.push_str(key);
            out.push(':');
            let next = redact_header_value_inline(input, val_start, key, out);
            return Some(next);
        }
    }
    // Multi-segment `key=value` including glued delimiters (`a=1,PASSWORD=FAKEVALUE`, `PASSWORD="alpha,beta"`).
    redact_glued_kv_token(input, idx, tok, cmd_name, out)
}

fn looks_like_bearer_secret(token: &str) -> bool {
    let cleaned = token.trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | ';' | ')' | ']'));
    if cleaned.len() < 4 || is_prose_bearer_word(cleaned) {
        return false;
    }
    cleaned.bytes().any(|b| b.is_ascii_digit())
        || cleaned.contains('.')
        || cleaned.contains('_')
        || cleaned.contains('-')
        || (cleaned.bytes().any(|b| b.is_ascii_uppercase())
            && cleaned.bytes().any(|b| b.is_ascii_lowercase()))
        || (cleaned.len() >= 4
            && cleaned
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()))
}

#[allow(
    clippy::too_many_lines,
    reason = "single-pass command/header/kv scanner preserves command context and shell separator boundaries"
)]
fn redact_headers_and_kv(input: &str, depth: u8) -> String {
    let mut out = String::with_capacity(input.len());
    let mut idx = 0;
    let bytes = input.as_bytes();
    let mut redact_next_arg = false;
    let mut after_header_flag = false;
    let mut cmd_name: Option<String> = None;
    while idx < bytes.len() {
        let ch = input[idx..].chars().next().expect("valid char boundary");
        if ch.is_whitespace() {
            if matches!(ch, '\n' | '\r') {
                cmd_name = None;
                after_header_flag = false;
            }
            out.push(ch);
            idx += ch.len_utf8();
            continue;
        }
        if redact_next_arg {
            let consumed = consume_value_span(&input[idx..]);
            out.push_str("[REDACTED]");
            idx += consumed.max(1);
            redact_next_arg = false;
            after_header_flag = false;
            continue;
        }
        if let Some(next_idx) = try_redact_quoted_span(input, idx, depth, &mut out) {
            idx = next_idx;
            after_header_flag = false;
            continue;
        }
        let tok_len = input[idx..]
            .find(char::is_whitespace)
            .unwrap_or(input.len() - idx);
        let raw_tok = &input[idx..idx + tok_len];
        if is_pure_shell_operator(raw_tok) {
            cmd_name = None;
            after_header_flag = false;
            out.push_str(raw_tok);
            idx += tok_len;
            continue;
        }
        // H5: NEVER bypass redaction on tokens ending with `;` or `|` (e.g. `PASSWORD=FAKEVALUE;`).
        let (tok, trail) = split_trailing_shell_ops(raw_tok);
        let core_len = tok.len();
        if cmd_name.is_none() && !tok.contains('=') && !tok.starts_with('-') {
            let normalized = normalized_command_name(tok);
            if !matches!(
                normalized.as_str(),
                "sudo" | "env" | "command" | "nohup" | "export"
            ) {
                cmd_name = Some(normalized);
            }
        }
        let was_header_flag = after_header_flag;
        after_header_flag = matches!(tok, "-H" | "--header") && trail.is_empty();
        let next_peek = if trail.is_empty() {
            input[idx + tok_len..]
                .trim_start_matches([' ', '\t'])
                .split_whitespace()
                .next()
                .unwrap_or("")
        } else {
            ""
        };
        let is_ctx_p = tok == "-p" && cmd_name.as_deref().is_some_and(is_password_short_p_command);
        let is_ctx_a = tok == "-a" && cmd_name.as_deref() == Some("redis-cli");
        let is_ctx_user = matches!(tok, "-u" | "--user")
            && (cmd_name.as_deref().is_some_and(is_http_user_flag_command)
                || (next_peek.contains(':') && !next_peek.starts_with('-')));
        if trail.is_empty()
            && (is_sensitive_flag(tok)
                || is_ctx_p
                || is_ctx_a
                || is_ctx_user
                || (was_header_flag && is_auth_scheme(tok)))
        {
            out.push_str(tok);
            redact_next_arg = true;
            idx += tok_len;
            continue;
        }
        if trail.is_empty()
            && tok.eq_ignore_ascii_case("bearer")
            && looks_like_bearer_secret(next_peek)
        {
            out.push_str(tok);
            redact_next_arg = true;
            idx += tok_len;
            continue;
        }
        if let Some(next_idx) =
            try_redact_unquoted_header_or_kv(input, idx, tok, cmd_name.as_deref(), &mut out)
        {
            if next_idx == idx + core_len && !trail.is_empty() {
                out.push_str(trail);
                cmd_name = None;
                after_header_flag = false;
                idx += tok_len;
            } else {
                idx = next_idx;
            }
            continue;
        }
        if looks_like_standalone_secret(tok) {
            out.push_str("[REDACTED]");
        } else {
            out.push_str(tok);
        }
        if !trail.is_empty() {
            out.push_str(trail);
            cmd_name = None;
            after_header_flag = false;
        }
        idx += tok_len;
    }
    out
}

/// Masks secret credentials (tokens, API keys, auth headers, cookies, URL userinfo & query
/// secrets, JSON secret fields, PEM blocks, and nested quoted/unquoted flags/kv pairs) while
/// preserving non-secret UX text (H5, R3-L2).
#[must_use]
pub(crate) fn redact_sensitive_text(raw: &str) -> String {
    let no_pem = redact_pem_blocks(raw);
    let no_url = redact_url_credentials_and_queries(&no_pem);
    let no_json = redact_json_fields(&no_url);
    redact_headers_and_kv(&no_json, 0)
}

fn prev_non_ws_token(before: &str) -> &str {
    before.split_whitespace().last().unwrap_or("")
}

pub(crate) fn authority_terminator(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '/' | '?' | '#' | '@' | ')' | ']' | '}' | '"' | '\'' | '>' | ',' | ';' | '`'
        )
}

pub(crate) fn unfinished_authority(token: &str) -> Option<usize> {
    let start = token.rfind("://")? + 3;
    (!token[start..].contains(authority_terminator)).then_some(start)
}

/// Applies `redact_sensitive_text` and additionally holds back any trailing incomplete
/// credential context (partial URL userinfo, partial Bearer/Basic/-u value, partial secret
/// prefix) while streaming deltas are still arriving. Strictly UTF-8 char-boundary safe (R4-H1, H5).
#[must_use]
pub(crate) fn redact_streaming_text(raw: &str) -> String {
    let redacted = redact_sensitive_text(raw);
    if raw.is_empty() || raw.ends_with(char::is_whitespace) {
        return redacted;
    }
    // R4-H1: advance past the FULL UTF-8 width of the whitespace char (handles U+3000, U+00A0, etc.).
    let split_at = redacted
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map_or(0, |(i, c)| i + c.len_utf8());
    let before = &redacted[..split_at];
    let tail_tok = &redacted[split_at..];

    if let Some(start) = unfinished_authority(tail_tok) {
        return format!("{before}{}[…]", &tail_tok[..start]);
    }

    // Hold back trailing partial value after `Bearer`/`bearer` or `-u`/`--user`.
    let prev = prev_non_ws_token(before);
    if !tail_tok.contains("[REDACTED") {
        if prev.eq_ignore_ascii_case("bearer") && !is_prose_bearer_word(tail_tok) {
            let uppercase_scheme = matches!(prev, "Bearer" | "BEARER");
            let cred_shaped = tail_tok.bytes().any(|b| {
                b.is_ascii_uppercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-' | b'.')
            });
            if uppercase_scheme || cred_shaped {
                let mut held = before.to_owned();
                held.push_str("[…]");
                return held;
            }
        }
        if matches!(prev, "-u" | "--user") {
            let mut held = before.to_owned();
            held.push_str("[…]");
            return held;
        }
    }

    if looks_like_partial_secret_prefix(tail_tok) {
        let mut held = before.to_owned();
        held.push_str("[…]");
        return held;
    }
    redacted
}

pub(crate) fn find_unclosed_quote(line: &str) -> Option<(u8, bool, usize)> {
    let mut open = None;
    let mut escaped = false;
    for (i, b) in line.bytes().enumerate() {
        if escaped {
            escaped = false;
        } else if open.is_some() && b == b'\\' {
            escaped = true;
        } else if open.is_some_and(|(q, _)| q == b) {
            open = None;
        } else if open.is_none() && matches!(b, b'"' | b'\'') {
            open = Some((b, i));
        }
    }
    open.map(|(quote, pos)| (quote, escaped, pos))
}

fn line_has_http_user_command(line: &str) -> bool {
    line.split_whitespace()
        .next()
        .is_some_and(|cmd| is_http_user_flag_command(&normalized_command_name(cmd)))
}

/// Attached `-u` value (`-ualice:secret`, `curl -u"...`) that the redactor masks.
fn is_attached_user_value(tok: &str, line: &str) -> bool {
    tok.strip_prefix("-u").is_some_and(|value| {
        !value.is_empty() && (value.contains(':') || line_has_http_user_command(line))
    })
}

/// Whether the text before an unclosed quote opens a credential value (`KEY = "`,
/// `$env:KEY="`, `--user="`, `Authorization: "`, `curl -u "`, `curl -u"`, `-ualice:"`).
pub(crate) fn quote_opens_secret(line_before_quote: &str) -> bool {
    let lhs = line_before_quote.trim_end_matches([' ', '\t']);
    let tok = lhs.rsplit(char::is_whitespace).next().unwrap_or("");
    if is_attached_user_value(tok, lhs) || (tok == "-u" && line_has_http_user_command(lhs)) {
        return true;
    }
    lhs.strip_suffix(['=', ':']).is_some_and(|key| {
        let key = key.trim_end_matches([' ', '\t']);
        let key = key
            .rsplit(|c: char| c.is_whitespace() || matches!(c, ';' | '&' | ',' | '(' | '{' | '['))
            .next()
            .unwrap_or("");
        is_sensitive_key_name(key) || matches!(key.to_ascii_lowercase().as_str(), "--user" | "-u")
    })
}

pub(crate) fn active_tail_has_sensitive_context(buf: &str) -> bool {
    let split_at = buf
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map_or(0, |(i, c)| i + c.len_utf8());
    let before = &buf[..split_at];
    let tail_tok = &buf[split_at..];
    if unfinished_authority(tail_tok).is_some()
        || looks_like_partial_secret_prefix(tail_tok)
        || looks_like_standalone_secret(tail_tok)
    {
        return true;
    }
    if let Some(eq_pos) = tail_tok.find('=') {
        let before_eq = &tail_tok[..eq_pos];
        let key_start = before_eq
            .rfind([';', '&', ',', '(', '{', '['])
            .map_or(0, |pos| pos + 1);
        let key = &before_eq[key_start..];
        if is_sensitive_key_name(key)
            || matches!(key.to_ascii_lowercase().as_str(), "--user" | "-u")
        {
            return true;
        }
    }
    let prev = prev_non_ws_token(before);
    let line = before.rsplit(['\n', '\r']).next().unwrap_or(before);
    // Spaced assignments (`KEY = value`, `KEY =value`, `KEY= value`) and attached `-u` values.
    let spaced_key = if prev == "=" {
        prev_non_ws_token(before.trim_end().strip_suffix('=').unwrap_or(""))
    } else if tail_tok.starts_with('=') {
        prev
    } else {
        prev.strip_suffix('=').unwrap_or("")
    };
    is_sensitive_key_name(spaced_key)
        || is_attached_user_value(tail_tok, line)
        || is_sensitive_flag(prev)
        || prev.eq_ignore_ascii_case("bearer")
        || matches!(prev, "-u" | "--user")
        || prev.strip_suffix(':').is_some_and(is_sensitive_key_name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::progress_card::Card;

    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "exhaustive UTF-8, split-boundary, long-truncation, LiveStream, and UX preservation matrix"
    )]
    fn redaction_covers_utf8_all_split_boundaries_long_truncation_and_ux_preservation() {
        // R4-H1: multi-byte whitespace (U+3000 ideographic space, U+00A0 NBSP), Hangul, emoji MUST NOT panic.
        for sample in [
            "a\u{3000}b",
            "한글\u{3000}테스트\u{00A0}🚀sk-123",
            "hello\u{00A0}world",
            "전각\u{3000}공백\u{3000}끝",
        ] {
            let mut card = Card::new("label".into());
            card.append_thought(sample);
            let live = card.running();
            assert!(!live.is_empty());
        }

        // R3-L2 & H5: plain non-secret queries, flags, and shell commands MUST remain untouched.
        for clean in [
            "grep -u",
            "sort -u",
            "diff -u",
            "python -u",
            "grep -u \"foo bar\" notes.txt",
            "python -u \"my script.py\"",
            "basic rust tutorial",
            "bearer token guide",
            "bearer oauth2.0 guide",
            "cargo test -p cdr-runtime",
            "mkdir -p foo/bar",
            "--max-tokens=100",
            "model --max-tokens=2048 --input-tokens=512",
        ] {
            assert_eq!(
                redact_sensitive_text(clean),
                clean,
                "false-positive redaction on `{clean}`"
            );
            assert_eq!(
                redact_streaming_text(clean),
                clean,
                "streaming false-positive redaction on `{clean}`"
            );
        }

        // Exhaustive EVERY-character-boundary split test across all H5 counterexamples!
        let split_cases = [
            (r#"$env:PASSWORD = "FAKEVALUE""#, "FAKEVALUE"),
            (r#"PASSWORD = "FAKEVALUE""#, "FAKEVALUE"),
            ("$env:PASSWORD=FAKEVALUE", "FAKEVALUE"),
            ("export API_KEY = 'FAKEVALUE'; echo ok", "FAKEVALUE"),
            ("API_TOKENS=FAKEVALUE", "FAKEVALUE"),
            ("curl -ualice:FAKEVALUE", "FAKEVALUE"),
            (r#"curl -u"alice:FAKEVALUE ABC" -L"#, "ABC"),
            ("curl -u'alice:FAKEVALUE ABC' -L", "ABC"),
            (r#"curl -ualice:"FAKEVALUE ABC" -L"#, "ABC"),
            (
                "visit https://user:FAKEVALUE@example.invalid/v1 done",
                "FAKEVALUE",
            ),
            ("header Bearer DEMO12345 done", "DEMO12345"),
            ("header Bearer DEMO12345 done", "DEMO"),
            ("header bearer DEMO12345 done", "DEMO12345"),
            ("Authorization: Bot FAKEVALUE\nnext", "FAKEVALUE"),
            ("Authorization: CustomScheme FAKEVALUE\nnext", "FAKEVALUE"),
            ("a=1,PASSWORD=FAKEVALUE ok", "FAKEVALUE"),
            ("export PASSWORD=FAKEVALUE; echo ok", "FAKEVALUE"),
            ("export PASSWORD=FAKEVALUE|cat", "FAKEVALUE"),
            ("PASSWORD=\"alpha,beta\" ok", "alpha"),
            ("PASSWORD=\"alpha,beta\" ok", "beta"),
            ("PASSWORD=Alpha:Beta ok", "Alpha"),
            ("PASSWORD=Alpha:Beta ok", "Beta"),
            (
                "curl -u alice:FAKEVALUE https://example.invalid",
                "FAKEVALUE",
            ),
            (
                "curl --user=alice:FAKEVALUE https://example.invalid",
                "FAKEVALUE",
            ),
            (
                r#"curl "https://example.invalid/?token=FAKEVALUE""#,
                "FAKEVALUE",
            ),
            (r#"{"ok":1,"token":"FAKEVALUE"}"#, "FAKEVALUE"),
            ("Authorization:Bearer FAKEVALUE ok", "FAKEVALUE"),
            ("Cookie: a=A; sid=FAKEVALUE\nnext", "FAKEVALUE"),
            ("sh -c 'export PASSWORD=FAKEVALUE'", "FAKEVALUE"),
            ("key sk-proj-PARTIAL1234567890 done", "PARTIAL123"),
            (
                "jwt eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SIGSECRET999 done",
                "SIGSECRET999",
            ),
        ];
        for (input, secret) in split_cases {
            let full = redact_sensitive_text(input);
            assert!(
                !full.contains(secret),
                "full redact leaked `{secret}` in `{full}` from `{input}`"
            );
            // Verify Card label & tool title never leak in either running() or finished().
            let mut label_card = Card::new(input.into());
            label_card.upsert_tool(
                "t1",
                Some("shell".into()),
                Some(input.into()),
                Some("completed".into()),
                None,
            );
            assert!(
                !label_card.running().contains(secret),
                "card.running() leaked `{secret}` from `{input}`"
            );
            assert!(
                !label_card.finished("✅ 완료").contains(secret),
                "card.finished() leaked `{secret}` from `{input}`"
            );
            let boundaries: Vec<usize> = input
                .char_indices()
                .map(|(i, _)| i)
                .chain(std::iter::once(input.len()))
                .collect();
            for &split in &boundaries[1..boundaries.len() - 1] {
                let mut card = Card::new("model".into());
                card.append_thought(&input[..split]);
                let mid = card.running();
                assert!(
                    !mid.contains(secret),
                    "mid-split({split}) leaked `{secret}` in `{mid}` from `{input}`"
                );
                card.append_thought(&input[split..]);
                let end = card.running();
                assert!(
                    !end.contains(secret),
                    "post-split({split}) leaked `{secret}` in `{end}` from `{input}`"
                );
            }
            // Multi-piece (3-delta) streaming check.
            if boundaries.len() >= 4 {
                let b1 = boundaries[boundaries.len() / 3];
                let b2 = boundaries[(boundaries.len() * 2) / 3];
                let mut card3 = Card::new("model".into());
                for piece in [&input[..b1], &input[b1..b2], &input[b2..]] {
                    card3.append_thought(piece);
                    let view = card3.running();
                    assert!(
                        !view.contains(secret),
                        "3-piece split leaked `{secret}` in `{view}` from `{input}`"
                    );
                }
            }
        }
    }
}
