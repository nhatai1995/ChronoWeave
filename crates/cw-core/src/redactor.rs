use std::collections::HashMap;
use std::sync::OnceLock;

use regex::Regex;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedactResult {
    pub text: String,
    pub redactions: usize,
    pub matched_rules: Vec<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AllowlistMode {
    StrictPlaceholderOnly,
    Standard,
}

struct SecretRule {
    id: &'static str,
    keywords: &'static [&'static str],
    pattern: &'static str,
    compiled: OnceLock<Regex>,
    secret_group: usize,
    min_entropy: Option<f64>,
    allowlist: AllowlistMode,
}

impl SecretRule {
    const fn new(
        id: &'static str,
        keywords: &'static [&'static str],
        pattern: &'static str,
        secret_group: usize,
        min_entropy: Option<f64>,
        allowlist: AllowlistMode,
    ) -> Self {
        Self {
            id,
            keywords,
            pattern,
            compiled: OnceLock::new(),
            secret_group,
            min_entropy,
            allowlist,
        }
    }

    fn regex(&self) -> &Regex {
        self.compiled
            .get_or_init(|| Regex::new(self.pattern).expect("valid static secret regex"))
    }
}

static DEFAULT_REDACTOR: OnceLock<SecretRedactor> = OnceLock::new();

/// Secret redactor adapted from common rules in `gitleaks.toml` (MIT License).
pub struct SecretRedactor {
    rules: Vec<SecretRule>,
}

impl Default for SecretRedactor {
    fn default() -> Self {
        Self::new()
    }
}

impl SecretRedactor {
    pub fn global() -> &'static Self {
        DEFAULT_REDACTOR.get_or_init(Self::new)
    }

    pub fn new() -> Self {
        let mut rules = Vec::new();
        rules.extend(provider_token_rules());
        rules.extend(generic_and_structured_rules());
        Self { rules }
    }

    pub fn redact(&self, input: &str) -> RedactResult {
        if input.is_empty() {
            return RedactResult {
                text: String::new(),
                redactions: 0,
                matched_rules: Vec::new(),
            };
        }

        let lower_input = input.to_ascii_lowercase();
        let mut spans = Vec::new();

        for rule in &self.rules {
            if !keyword_hit(&lower_input, rule.keywords) {
                continue;
            }
            collect_rule_matches(rule, input, &mut spans);
        }

        if spans.is_empty() {
            return RedactResult {
                text: input.to_string(),
                redactions: 0,
                matched_rules: Vec::new(),
            };
        }

        apply_merged_redactions(input, spans)
    }
}

fn provider_token_rules() -> Vec<SecretRule> {
    vec![
        SecretRule::new(
            "pem-private-key",
            &["private key-----"],
            r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----(?:[\s\S]*?-----END [A-Z0-9 ]*PRIVATE KEY-----|(?:\r?\n(?:Proc-Type:[^\r\n]*|DEK-Info:[^\r\n]*|[A-Za-z0-9+/=]{12,}|\.{3}))+|[ \t]+[A-Za-z0-9+/=]{12,})",
            0,
            None,
            AllowlistMode::StrictPlaceholderOnly,
        ),
        SecretRule::new(
            "pem-private-key-tail",
            &["private key-----"],
            r"(?m)^(?:[A-Za-z0-9+/=]{16,}\r?\n)*[A-Za-z0-9+/=]{2,}\r?\n-----END [A-Z0-9 ]*PRIVATE KEY-----",
            0,
            None,
            AllowlistMode::StrictPlaceholderOnly,
        ),
        SecretRule::new(
            "aws-access-key-id",
            &["a3t", "akia", "asia", "agpa", "aida", "aroa", "aipa", "anpa", "anva"],
            r"\b((?:A3T[A-Z0-9]|AKIA|ASIA|AGPA|AIDA|AROA|AIPA|ANPA|ANVA)[A-Z0-9]{16})\b",
            1,
            None,
            AllowlistMode::StrictPlaceholderOnly,
        ),
        SecretRule::new(
            "aws-secret-access-key",
            &["aws_secret", "secretaccesskey"],
            r#"(?i)["']?(?:aws_secret_access_key|aws_secret_key|aws_secret|SecretAccessKey)["']?\s*[:=]\s*['"]?([A-Za-z0-9/+=]{40})['"]?"#,
            1,
            Some(3.2),
            AllowlistMode::StrictPlaceholderOnly,
        ),
        SecretRule::new(
            "gcp-api-key",
            &["aiza"],
            r"\b(AIza[0-9A-Za-z\-_]{35})\b",
            1,
            None,
            AllowlistMode::StrictPlaceholderOnly,
        ),
        SecretRule::new(
            "azure-storage-key",
            &["accountkey="],
            r"AccountKey=([A-Za-z0-9+/=]{44,88})",
            1,
            None,
            AllowlistMode::StrictPlaceholderOnly,
        ),
        SecretRule::new(
            "cloudflare-api-token",
            &["cloudflare", "cf_api_token"],
            r#"(?i)["']?(?:cloudflare[_-]?(?:api[_-]?)?token|cf_api_token)["']?\s*[:=]\s*['"]?([A-Za-z0-9_-]{35,60})['"]?"#,
            1,
            Some(3.2),
            AllowlistMode::StrictPlaceholderOnly,
        ),
        SecretRule::new(
            "digitalocean-pat",
            &["dop_v1_", "doo_v1_", "dor_v1_"],
            r"\b((?:dop|doo|dor)_v1_[a-f0-9]{64})\b",
            1,
            None,
            AllowlistMode::StrictPlaceholderOnly,
        ),
        SecretRule::new(
            "anthropic-api-key",
            &["sk-ant-"],
            r"\b(sk-ant-(?:api\d{2}-)?[A-Za-z0-9_-]{20,})\b",
            1,
            None,
            AllowlistMode::StrictPlaceholderOnly,
        ),
        SecretRule::new(
            "openai-api-key",
            &["sk-"],
            r"\b(sk-(?:proj-|svcacct-|admin-)?[A-Za-z0-9_-]{20,})\b",
            1,
            Some(3.1),
            AllowlistMode::Standard,
        ),
        SecretRule::new(
            "huggingface-token",
            &["hf_"],
            r"\b(hf_[A-Za-z]{20,60})\b",
            1,
            None,
            AllowlistMode::Standard,
        ),
        SecretRule::new(
            "groq-api-key",
            &["gsk_"],
            r"\b(gsk_[A-Za-z0-9]{20,80})\b",
            1,
            None,
            AllowlistMode::StrictPlaceholderOnly,
        ),
        SecretRule::new(
            "github-pat",
            &["ghp_", "gho_", "ghu_", "ghs_", "ghr_"],
            r"\b((?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,255})\b",
            1,
            None,
            AllowlistMode::StrictPlaceholderOnly,
        ),
        SecretRule::new(
            "github-fine-grained-pat",
            &["github_pat_"],
            r"\b(github_pat_[A-Za-z0-9_]{22,255})\b",
            1,
            None,
            AllowlistMode::StrictPlaceholderOnly,
        ),
        SecretRule::new(
            "gitlab-pat",
            &["glpat-"],
            r"\b(glpat-[A-Za-z0-9\-_]{20,})\b",
            1,
            None,
            AllowlistMode::StrictPlaceholderOnly,
        ),
        SecretRule::new(
            "npm-access-token",
            &["npm_"],
            r"\b(npm_[A-Za-z0-9]{30,})\b",
            1,
            None,
            AllowlistMode::StrictPlaceholderOnly,
        ),
        SecretRule::new(
            "pypi-api-token",
            &["pypi-"],
            r"\b(pypi-[A-Za-z0-9\-_]{30,})\b",
            1,
            None,
            AllowlistMode::StrictPlaceholderOnly,
        ),
        SecretRule::new(
            "slack-token",
            &["xoxb-", "xoxp-", "xoxa-", "xoxr-", "xoxs-"],
            r"\b(xox[bpars]-[0-9A-Za-z\-]{10,})\b",
            1,
            None,
            AllowlistMode::StrictPlaceholderOnly,
        ),
        SecretRule::new(
            "slack-webhook",
            &["hooks.slack.com"],
            r"(https://hooks\.slack\.com/services/T[A-Z0-9]+/B[A-Z0-9]+/[A-Za-z0-9]+)",
            1,
            None,
            AllowlistMode::StrictPlaceholderOnly,
        ),
        SecretRule::new(
            "discord-webhook",
            &["discord.com/api/webhooks", "discordapp.com/api/webhooks"],
            r"(https://(?:ptb\.|canary\.)?discord(?:app)?\.com/api/webhooks/\d+/[A-Za-z0-9_-]+)",
            1,
            None,
            AllowlistMode::StrictPlaceholderOnly,
        ),
        SecretRule::new(
            "stripe-secret-key",
            &["sk_live_", "sk_test_", "rk_live_", "rk_test_"],
            r"\b((?:sk|rk)_(?:live|test)_[0-9A-Za-z]{16,99})\b",
            1,
            None,
            AllowlistMode::StrictPlaceholderOnly,
        ),
        SecretRule::new(
            "twilio-api-key",
            &["sk"],
            r"\b(SK[0-9a-fA-F]{32})\b",
            1,
            Some(3.0),
            AllowlistMode::Standard,
        ),
        SecretRule::new(
            "sendgrid-api-key",
            &["sg."],
            r"\b(SG\.[A-Za-z0-9_-]{16,32}\.[A-Za-z0-9_-]{30,60})\b",
            1,
            None,
            AllowlistMode::StrictPlaceholderOnly,
        ),
        SecretRule::new(
            "telegram-bot-token",
            &[":aa"],
            r"\b(\d{8,10}:AA[A-Za-z0-9_-]{30,40})\b",
            1,
            None,
            AllowlistMode::StrictPlaceholderOnly,
        ),
        SecretRule::new(
            "hashicorp-vault-token",
            &["hvs."],
            r"\b(hvs\.[A-Za-z0-9_-]{20,})\b",
            1,
            None,
            AllowlistMode::StrictPlaceholderOnly,
        ),
        SecretRule::new(
            "mailgun-api-key",
            &["key-"],
            r"\b(key-[0-9a-f]{32})\b",
            1,
            Some(3.0),
            AllowlistMode::Standard,
        ),
        SecretRule::new(
            "jwt-token",
            &["eyj"],
            r"\b(eyJ[A-Za-z0-9_-]{6,}\.eyJ[A-Za-z0-9_-]{6,}\.[A-Za-z0-9_-]{8,})\b",
            1,
            None,
            AllowlistMode::StrictPlaceholderOnly,
        ),
    ]
}

fn generic_and_structured_rules() -> Vec<SecretRule> {
    vec![
        SecretRule::new(
            "bearer-auth-header",
            &["bearer"],
            r"(?i)Authorization\s*:\s*Bearer\s+([A-Za-z0-9\-._~+/]{12,}=*)",
            1,
            None,
            AllowlistMode::StrictPlaceholderOnly,
        ),
        SecretRule::new(
            "basic-auth-header",
            &["basic"],
            r"(?i)Authorization\s*:\s*Basic\s+([A-Za-z0-9+/]{12,}=*)",
            1,
            None,
            AllowlistMode::StrictPlaceholderOnly,
        ),
        SecretRule::new(
            "db-uri-credentials",
            &["://"],
            r#"(?i)\b(?:postgres(?:ql)?|mysql|mariadb|mongodb|redis|rediss|amqps?|mssql)(?:\+[a-z0-9._-]+)?://[^:\s/@'"]*:([^@\s'"]{3,})@[^\s'"]+"#,
            1,
            None,
            AllowlistMode::StrictPlaceholderOnly,
        ),
        SecretRule::new(
            "http-uri-credentials",
            &["://"],
            r#"(?i)\bhttps?://[^:\s/@'"]*:([^@\s'"]{6,})@[^\s'"]+"#,
            1,
            None,
            AllowlistMode::StrictPlaceholderOnly,
        ),
        SecretRule::new(
            "x-api-key-header",
            &["x-api-key"],
            r#"(?i)X-Api-Key\s*:\s*([^\s'"`,;]{6,})"#,
            1,
            None,
            AllowlistMode::StrictPlaceholderOnly,
        ),
        SecretRule::new(
            "curl-user-password",
            &["curl"],
            r#"(?i)\bcurl\b[^\r\n]*\s(?:-u|--user)\s+['"]?[^:\s'"]+:([^\s'"]{3,})['"]?"#,
            1,
            None,
            AllowlistMode::StrictPlaceholderOnly,
        ),
        SecretRule::new(
            "cli-short-password",
            &["-p"],
            r#"(?i)\b(?:mysql|mysqldump|psql|redis-cli)\b[^\r\n]*\s-p([^\s'"`]{4,})"#,
            1,
            None,
            AllowlistMode::StrictPlaceholderOnly,
        ),
        SecretRule::new(
            "app-key-base64",
            &["app_key"],
            r#"(?i)\bAPP_KEY\s*=\s*(base64:[A-Za-z0-9+/=]{16,})"#,
            1,
            None,
            AllowlistMode::StrictPlaceholderOnly,
        ),
        SecretRule::new(
            "cli-secret-flag",
            &["--password", "--passwd", "--pass", "--token", "--api-key", "--secret", "--access-token", "--auth-token", "--private-key", "--signing-key"],
            r#"(?i)(?:^|\s)--(?:password|passwd|pass|token|api-key|secret|access-token|auth-token|private-key|signing-key)(?:[ \t]+|=)['"]?([^\s'"`,;}\)]{4,})['"]?"#,
            1,
            None,
            AllowlistMode::StrictPlaceholderOnly,
        ),
        SecretRule::new(
            "explicit-password-kv-quoted",
            &["pass", "pwd"],
            r#"(?i)(?:["']?(?:[A-Z0-9_]*(?:DB_PASS(?:WORD)?|PASSWORD|PASSWD))["']?)[ \t]*[:=][ \t]*['"]([^'"\r\n]{4,})['"]"#,
            1,
            None,
            AllowlistMode::StrictPlaceholderOnly,
        ),
        SecretRule::new(
            "explicit-password-kv-unquoted",
            &["pass", "pwd"],
            r#"(?i)(?:["']?(?:[A-Z0-9_]*(?:DB_PASS(?:WORD)?|PASSWORD|PASSWD))["']?)[ \t]*[:=][ \t]*([^\s'"`,;}\)]{4,})"#,
            1,
            None,
            AllowlistMode::StrictPlaceholderOnly,
        ),
        SecretRule::new(
            "explicit-secret-kv-quoted",
            &["key", "secret", "token", "pass", "pwd"],
            r#"(?i)(?:["']?(?:[A-Z0-9_]*(?:API_?KEY|ACCESS_?KEY(?:_ID)?|SECRET_?(?:ACCESS_)?KEY|CLIENT_SECRET|SESSION_?TOKEN|ACCESS_?TOKEN|AUTH_?TOKEN|PRIVATE_?TOKEN|REFRESH_?TOKEN|JWT_SECRET|SIGNING_KEY|PRIVATE_KEY|DB_PASS(?:WORD)?|PASSWORD|PASSWD|SECRET|API_TOKEN))["']?)[ \t]*[:=][ \t]*['"]([^'"\r\n]{6,})['"]"#,
            1,
            None,
            AllowlistMode::StrictPlaceholderOnly,
        ),
        SecretRule::new(
            "explicit-secret-kv-unquoted",
            &["key", "secret", "token", "pass", "pwd"],
            r#"(?i)(?:["']?(?:[A-Z0-9_]*(?:API_?KEY|ACCESS_?KEY(?:_ID)?|SECRET_?(?:ACCESS_)?KEY|CLIENT_SECRET|SESSION_?TOKEN|ACCESS_?TOKEN|AUTH_?TOKEN|PRIVATE_?TOKEN|REFRESH_?TOKEN|JWT_SECRET|SIGNING_KEY|PRIVATE_KEY|DB_PASS(?:WORD)?|PASSWORD|PASSWD|SECRET|API_TOKEN))["']?)[ \t]*[:=][ \t]*([^\s'"`,;}\)]{6,})"#,
            1,
            None,
            AllowlistMode::StrictPlaceholderOnly,
        ),
        SecretRule::new(
            "generic-token-kv",
            &["token"],
            r#"(?i)\b[A-Z0-9_]*TOKEN\b[ \t]*[:=][ \t]*['"]?([^\s'"`,;}\)]{8,})['"]?"#,
            1,
            None,
            AllowlistMode::StrictPlaceholderOnly,
        ),
    ]
}

fn keyword_hit(lower_input: &str, keywords: &[&str]) -> bool {
    keywords.is_empty() || keywords.iter().any(|kw| lower_input.contains(kw))
}

fn collect_rule_matches(
    rule: &SecretRule,
    input: &str,
    spans: &mut Vec<(usize, usize, &'static str)>,
) {
    for caps in rule.regex().captures_iter(input) {
        let Some(m) = caps.get(rule.secret_group) else {
            continue;
        };
        let secret = m.as_str();
        if is_allowlisted(secret, rule.allowlist) {
            continue;
        }
        if let Some(min_h) = rule.min_entropy {
            if shannon_entropy(secret) < min_h {
                continue;
            }
        }
        spans.push((m.start(), m.end(), rule.id));
    }
}

fn apply_merged_redactions(
    input: &str,
    mut spans: Vec<(usize, usize, &'static str)>,
) -> RedactResult {
    spans.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));

    let mut merged: Vec<(usize, usize, &'static str)> = Vec::with_capacity(spans.len());
    for span in spans {
        if let Some(prev) = merged.last_mut() {
            if span.0 <= prev.1 {
                if span.1 > prev.1 {
                    prev.1 = span.1;
                }
                continue;
            }
        }
        merged.push(span);
    }

    let mut out = String::with_capacity(input.len());
    let mut last = 0usize;
    let mut matched_rules = Vec::new();
    for (start, end, rule_id) in &merged {
        out.push_str(&input[last..*start]);
        out.push_str("[REDACTED:");
        out.push_str(rule_id);
        out.push(']');
        last = *end;
        if !matched_rules.contains(rule_id) {
            matched_rules.push(*rule_id);
        }
    }
    out.push_str(&input[last..]);

    RedactResult {
        text: out,
        redactions: merged.len(),
        matched_rules,
    }
}

pub fn shannon_entropy(s: &str) -> f64 {
    if s.is_empty() {
        return 0.0;
    }
    let mut counts: HashMap<u8, usize> = HashMap::new();
    for &b in s.as_bytes() {
        *counts.entry(b).or_insert(0) += 1;
    }
    let len = s.len() as f64;
    counts.values().fold(0.0, |acc, &c| {
        let p = c as f64 / len;
        acc - p * p.log2()
    })
}

fn is_allowlisted(val: &str, mode: AllowlistMode) -> bool {
    if is_placeholder_or_env_ref(val) {
        return true;
    }
    if mode == AllowlistMode::StrictPlaceholderOnly {
        return false;
    }
    if (val.len() == 40 || val.len() == 64) && val.bytes().all(|b| b.is_ascii_hexdigit()) {
        return true;
    }
    if is_uuid(val) {
        return true;
    }
    let low = val.to_ascii_lowercase();
    (val.contains('/') || val.contains('\\'))
        && [".rs", ".ts", ".js", ".py", ".md", ".toml", ".json", ".lock"]
            .iter()
            .any(|ext| low.ends_with(ext))
}

fn is_placeholder_or_env_ref(val: &str) -> bool {
    let low = val.to_ascii_lowercase();
    if low.contains("redacted")
        || is_env_var_reference(val)
        || (val.starts_with('<') && val.ends_with('>'))
    {
        return true;
    }

    if matches!(
        low.as_str(),
        "changeme"
            | "example"
            | "placeholder"
            | "dummy"
            | "password"
            | "secret"
            | "token"
            | "test"
            | "none"
            | "null"
            | "true"
            | "false"
    ) || low.contains("your_api_key")
        || low.contains("your-token")
        || low.contains("example_")
        || low.contains("dummy_")
    {
        return true;
    }

    val.len() >= 2 && val.as_bytes().windows(2).all(|w| w[0] == w[1])
}

fn is_env_var_reference(val: &str) -> bool {
    if let Some(after) = val.strip_prefix("${") {
        let inner = after.strip_suffix('}').unwrap_or(after);
        return !inner.is_empty()
            && inner
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_');
    }
    if let Some(rest) = val.strip_prefix('$') {
        return !rest.is_empty()
            && rest
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
    }
    false
}

fn is_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    b.iter().enumerate().all(|(idx, &ch)| {
        if matches!(idx, 8 | 13 | 18 | 23) {
            ch == b'-'
        } else {
            ch.is_ascii_hexdigit()
        }
    })
}
