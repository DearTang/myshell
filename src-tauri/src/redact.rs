//! Sensitive-field redaction for log output.
//!
//! Passwords / private keys are never logged in the first place (they only
//! live transiently in `ConnectionConfig` and the keyring). What CAN leak
//! through logs are connection *hosts*, *usernames*, and *proxy addresses* —
//! metadata that isn't a credential but is still private to the user (you
//! may not want your server IPs / hostnames shipped to us in a feedback
//! report). This module masks those before they reach `log::`.
//!
//! Strategy ("standard" redaction):
//!   - IP literal  → keep first + last segment, mask the middle:
//!       `192.168.1.10` → `192.*.*.10`
//!   - hostname    → keep first + last char, mask the middle:
//!       `myserver.com` → `m*********m`
//!   - username    → keep first + last char, mask the middle:
//!       `admin` → `a***n`
//!   - ≤2 chars    → `***` (not enough surface to partially reveal)
//!
//! Ports are NOT masked — they aren't personally identifying and are useful
//! for debugging (e.g. distinguishing :22 vs :2222).

/// True if the string looks like a dotted-quad IPv4 literal.
fn is_ipv4_like(s: &str) -> bool {
    let parts: Vec<&str> = s.split('.').collect();
    parts.len() == 4
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
}

/// Mask the middle of a string, keeping the first and last character.
/// Strings of length ≤ 2 collapse to `***`.
fn mask_middle(s: &str) -> String {
    let len = s.chars().count();
    if len <= 2 {
        return "***".to_string();
    }
    let chars: Vec<char> = s.chars().collect();
    let first = chars[0];
    let last = chars[len - 1];
    let masked = "*".repeat(len - 2);
    format!("{}{}{}", first, masked, last)
}

/// AI 出站上下文脱敏（完整规则）：私钥块、URL 内嵌凭据、Bearer、
/// 敏感键赋值、常见 token 前缀。返回 (脱敏后文本, 命中次数)。
pub fn redact_ai_text_with_count(text: &str) -> (String, usize) {
    apply_ai_redaction(text, true)
}

/// AI 出站上下文脱敏（完整规则）：私钥块、URL 内嵌凭据、Bearer、
/// 敏感键赋值、常见 token 前缀。
pub fn redact_ai_text(text: &str) -> String {
    apply_ai_redaction(text, true).0
}

pub fn redact_ai_attachment(text: &str) -> String {
    apply_ai_redaction(text, false).0
}

fn apply_ai_redaction(text: &str, include_assignments: bool) -> (String, usize) {
    use regex::Regex;
    use std::sync::LazyLock;

    static PEM: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?-----END [A-Z0-9 ]*PRIVATE KEY-----")
            .unwrap()
    });
    static URL_CRED: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\b([a-z][a-z0-9+.-]*://)([^/\s:@]+):([^/\s@]+)@").unwrap()
    });
    static BEARER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(authorization\s*:\s*bearer\s+|\bbearer\s+)[A-Za-z0-9._~+/=-]+").unwrap()
    });
    static ASSIGN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?i)\b([A-Z0-9_]*(?:PASSWORD|PASSWD|SECRET|TOKEN|API_KEY|APIKEY|ACCESS_KEY|PRIVATE_KEY|CREDENTIAL)[A-Z0-9_]*)\s*([:=])\s*("[^"]*"|'[^']*'|[^\s,;]+)"#,
        )
        .unwrap()
    });
    static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"\b(ghp_[A-Za-z0-9]{10,}|gho_[A-Za-z0-9]{10,}|github_pat_[A-Za-z0-9_]{20,}|sk-[A-Za-z0-9_-]{10,}|xox[baprs]-[A-Za-z0-9-]{10,}|AKIA[0-9A-Z]{16})\b",
        )
        .unwrap()
    });

    let pem = &*PEM;
    let url_cred = &*URL_CRED;
    let bearer = &*BEARER;
    let assign = &*ASSIGN;
    let token = &*TOKEN;

    let mut out = text.to_string();
    let mut count = 0usize;

    let n = pem.find_iter(&out).count();
    if n > 0 {
        out = pem.replace_all(&out, "[REDACTED PRIVATE KEY]").into_owned();
        count += n;
    }
    let n = url_cred.find_iter(&out).count();
    if n > 0 {
        out = url_cred.replace_all(&out, "${1}***@").into_owned();
        count += n;
    }
    let n = bearer.find_iter(&out).count();
    if n > 0 {
        out = bearer.replace_all(&out, "${1}***").into_owned();
        count += n;
    }
    if include_assignments {
        let n = assign.find_iter(&out).count();
        if n > 0 {
            out = assign
                .replace_all(&out, |c: &regex::Captures| format!("{}{}***", &c[1], &c[2]))
                .into_owned();
            count += n;
        }
    }
    let n = token.find_iter(&out).count();
    if n > 0 {
        out = token.replace_all(&out, "***").into_owned();
        count += n;
    }
    (out, count)
}

/// Redact a host (hostname or IP literal).
///
/// IPv4 keeps the first + last octet so a log reader can still tell two
/// different machines apart (`10.*.*.5` vs `10.*.*.9`) without learning the
/// full address. Hostnames get first + last char.
pub fn host(h: &str) -> String {
    let h = h.trim();
    if h.is_empty() {
        return String::new();
    }
    if is_ipv4_like(h) {
        let parts: Vec<&str> = h.split('.').collect();
        return format!("{}.*.*.{}", parts[0], parts[3]);
    }
    mask_middle(h)
}

/// Redact a username: keep first + last char, mask the middle.
pub fn user(u: &str) -> String {
    let u = u.trim();
    if u.is_empty() {
        return String::new();
    }
    mask_middle(u)
}

/// Best-effort secondary scrub for log text that was written by code paths
/// we don't control (russh internals, or a log file from a build before this
/// redaction existed). Runs simple regexes to catch:
///   - bare IPv4 literals  → `a.b.c.d` masked
///   - `user@host` SSH-style targets → mask both halves
///
/// This is deliberately conservative: it only rewrites things that match
/// narrow patterns, so it won't corrupt arbitrary log prose. It's a
/// defence-in-depth pass on top of the point-of-origin masking above.
pub fn scrub_log_text(text: &str) -> String {
    use regex::Regex;
    use std::sync::OnceLock;

    static IPV4: OnceLock<Regex> = OnceLock::new();
    static SSH_TARGET: OnceLock<Regex> = OnceLock::new();
    static WIN_HOME: OnceLock<Regex> = OnceLock::new();
    static UNIX_HOME: OnceLock<Regex> = OnceLock::new();

    let ipv4 =
        IPV4.get_or_init(|| Regex::new(r"\b(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})\b").unwrap());
    let ssh_target =
        SSH_TARGET.get_or_init(|| Regex::new(r"\b([A-Za-z0-9._-]+)@([A-Za-z0-9._-]+)\b").unwrap());
    // Home directories carry the local account name, which is exactly the PII
    // this module exists to keep out of feedback uploads. Neither the IPv4 nor
    // the user@host rule matches them: "C:\Users\alice\AppData\Roaming\myshell\logs"
    // has no dotted quad and no '@'. The feedback path is not hypothetical
    // either — `get_feedback_log` injects the log file's own path as a
    // `===== {path} =====` header before scrubbing.
    let win_home = WIN_HOME.get_or_init(|| Regex::new(r#"(?i)\\Users\\([^\\\s"']+)"#).unwrap());
    let unix_home = UNIX_HOME.get_or_init(|| Regex::new(r#"/(?:home|Users)/([^/\s"']+)"#).unwrap());

    let mut out = text.to_string();

    // IPv4: keep first + last octet.
    out = ipv4
        .replace_all(&out, |c: &regex::Captures| {
            format!("{}.*.*.{}", &c[1], &c[4])
        })
        .to_string();

    // Home directories first: a Windows profile path often contains an
    // `@`-less account name, but running this before the user@host rule avoids
    // partially masking `C:\Users\alice@corp` into something odd.
    out = win_home
        .replace_all(&out, |c: &regex::Captures| {
            format!("\\Users\\{}", user(&c[1]))
        })
        .to_string();
    out = unix_home
        .replace_all(&out, |c: &regex::Captures| format!("/home/{}", user(&c[1])))
        .to_string();

    // user@host targets — but only the SSH-style ones (skip email by requiring
    // the host part to not look like a mail domain heuristic isn't reliable,
    // so we just mask both halves; an email address leaking into an SSH log is
    // rare and masking it is the safe call).
    out = ssh_target
        .replace_all(&out, |c: &regex::Captures| {
            format!("{}@{}", user(&c[1]), host(&c[2]))
        })
        .to_string();

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipv4_keeps_first_and_last() {
        assert_eq!(host("192.168.1.10"), "192.*.*.10");
        assert_eq!(host("10.0.0.5"), "10.*.*.5");
    }

    #[test]
    fn hostname_keeps_ends() {
        // myserver.com = 12 chars → 10 masked middle chars
        assert_eq!(host("myserver.com"), "m**********m");
        // prod-db-01 = 10 chars → 8 masked middle chars
        assert_eq!(host("prod-db-01"), "p********1");
    }

    #[test]
    fn short_strings_collapse() {
        assert_eq!(host("a"), "***");
        assert_eq!(user("ab"), "***");
        assert_eq!(host(""), "");
    }

    #[test]
    fn user_masks_middle() {
        assert_eq!(user("admin"), "a***n");
        assert_eq!(user("root"), "r**t");
    }

    #[test]
    fn scrub_masks_home_directory_account_names() {
        // The feedback path injects the log file's own path
        // (`===== {path} =====`), and on Windows that path contains the local
        // account name. It used to survive scrubbing untouched.
        let scrubbed = scrub_log_text(
            r"===== C:\Users\alice\AppData\Roaming\myshell\logs\myshell-1.log =====",
        );
        assert!(
            !scrubbed.contains("alice"),
            "Windows account name leaked: {}",
            scrubbed
        );
        assert!(scrubbed.contains("myshell-1.log"));

        let unix = scrub_log_text("读取失败: /home/bob/project/a.txt");
        assert!(!unix.contains("bob"), "unix account name leaked: {}", unix);
    }

    #[test]
    fn ai_redaction_full_vs_attachment() {
        let sample = "export DB_PASSWORD=hunter2\n-----BEGIN OPENSSH PRIVATE KEY-----\nAAAA\n-----END OPENSSH PRIVATE KEY-----\nhttps://user:pass@example.com/x\nAuthorization: Bearer abc.def\nghp_1234567890abcdef\n";
        let (out, n) = redact_ai_text_with_count(sample);
        assert!(n >= 5, "expected >=5 redactions, got {n}: {out}");
        assert!(!out.contains("hunter2"));
        assert!(!out.contains("BEGIN OPENSSH PRIVATE KEY"));
        assert!(!out.contains("user:pass@"));
        assert!(!out.contains("abc.def"));
        assert!(!out.contains("ghp_1234567890abcdef"));

        let attachment = redact_ai_attachment("API_KEY=my-value\nghp_1234567890abcdef");
        assert!(attachment.contains("API_KEY=my-value"), "assignment must be kept for attachments");
        assert!(!attachment.contains("ghp_1234567890abcdef"));
        // 普通中文与路径不受影响
        let plain = "查看 /var/log/nginx/error.log 的最后 20 行";
        assert_eq!(redact_ai_text(plain), plain);
    }

    #[test]
    fn scrub_handles_ipv4_and_target() {
        let s = "connecting to 192.168.1.10 as admin@prod-server";
        let scrubbed = scrub_log_text(s);
        assert!(scrubbed.contains("192.*.*.10"));
        // admin(5)→a***n, prod-server(11)→p*********r
        assert!(scrubbed.contains("a***n@p*********r"));
        assert!(!scrubbed.contains("192.168.1.10"));
    }
}
