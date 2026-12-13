use crate::{Error, Result};
use regex::{Regex, RegexSet, RegexSetBuilder};
use std::sync::LazyLock;

pub(crate) const SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    ".hg",
    ".svn",
    "dist",
    "build",
    "out",
    "coverage",
    ".next",
    ".nuxt",
    ".cache",
    ".venv",
    "venv",
    "__pycache__",
    "target",
    ".idea",
    ".vscode",
    "vendor",
    "bower_components",
    ".turbo",
    ".parcel-cache",
];

// These recognizers cover the token families in the v0.4 policy. Reject the
// entire matching file, so even searches and content hashes cannot disclose it.
const TOKEN_RULES: &[&str] = &[
    // Conservative whole-file refusal for opaque configuration values.
    r#"(?im)(?:^|[\s{,])["']?(?:[a-z0-9_.-]*[_-])?(?:key|token|passwd|password|secret|credential|endpoint_value)["']?\s*[:=]\s*["']?[a-z0-9+/=_-]{24,}"#,
    r"(?m)^[A-Za-z0-9+/]{48,}={1,2}\r?$",
    r"[sѕ][kκ]-(?:proj-|svcacct-|admin-|ant-)?(?:\r?\n[ \t]*)?[A-Za-z0-9_-]{20,}",
    r"-----BEGIN (?:[A-Z0-9 ]+ )?PRIVATE KEY(?: BLOCK)?-----",
    r"(?:AKIA|ASIA|AGPA|AIDA|AROA)[0-9A-Z]{16}",
    r"(?:gh[pousr]_[A-Za-z0-9]{36,255}|github_pat_[A-Za-z0-9_]{60,255})",
    r"glpat-[A-Za-z0-9_-]{20,}",
    r"sk-(?:proj-|svcacct-|admin-|ant-)?[A-Za-z0-9_-]{20,}",
    r"AIza[0-9A-Za-z_-]{35}",
    r"xox[abposr]-[A-Za-z0-9-]{10,}",
    r"https://hooks\.slack\.com/services/[A-Za-z0-9/]+",
    r"(?:sk|rk)_(?:live|test)_[A-Za-z0-9]{20,}",
    r"npm_[A-Za-z0-9]{36}",
    r"hf_[A-Za-z0-9]{30,}",
    r"[0-9]{8,10}:AA[A-Za-z0-9_-]{33}",
    r"eyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}",
    r"Bearer\s+[A-Za-z0-9._~+/-]{16,}=*",
    r"Basic\s+[A-Za-z0-9+/]{16,}={0,2}",
    r"(?i)[a-z][a-z0-9+.-]*://[^\s:/@]+:[^\s@/]{3,}@[^\s]+",
];

static ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)[a-z0-9_.-]*(?:secret|token|passw(?:or)?d|passwd|pwd|api[_-]?key|",
        r"access[_-]?key|private[_-]?key|auth|credential)[a-z0-9_.-]*",
        r#"["']?\s*[:=]\s*(?:["'\x60]([^"'\x60\r\n]{4,})["'\x60]|([^\s"'\x60,;]{6,}))"#,
    ))
    .expect("static assignment detector")
});
static PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)^(?:true|false|null|undefined|none|nil|process\.env|os\.environ|getenv|",
        r"\$\{|\$\(|\{\{|<|\*{3,}|x{4,}|\.{3}|changeme|change_me|your[_-]|example|placeholder|redacted|\[REDACTED)"
    ))
    .expect("static placeholder detector")
});
static CODE_REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[A-Za-z_$][A-Za-z0-9_$.]*$|\(|^[\[{]").expect("static code-reference detector")
});
static ENV_ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[A-Z0-9_.-]+=\S").expect("static environment assignment detector")
});

pub(crate) struct SecretFilter(RegexSet);

impl SecretFilter {
    pub(crate) fn new(deny: &[String]) -> Result<Self> {
        if deny.len() > 16 || deny.iter().any(|p| p.is_empty() || p.len() > 512) {
            return Err(Error::InvalidSecretPolicy);
        }
        let rules = TOKEN_RULES
            .iter()
            .copied()
            .chain(deny.iter().map(String::as_str));
        RegexSetBuilder::new(rules)
            .size_limit(1024 * 1024)
            .dfa_size_limit(1024 * 1024)
            .build()
            .map(Self)
            .map_err(|_| Error::InvalidSecretPolicy)
    }

    pub(crate) fn patterns(&self) -> &[String] {
        self.0.patterns()
    }

    pub(crate) fn contains_secret(&self, text: &str) -> bool {
        if self.0.is_match(text) {
            return true;
        }
        ASSIGNMENT.captures_iter(text).any(|fields| {
            let quoted = fields.get(1);
            let Some(value) = quoted.or_else(|| fields.get(2)) else {
                return false;
            };
            let value = value.as_str().trim();
            !PLACEHOLDER.is_match(value)
                && value.len() >= 4
                && (quoted.is_some()
                    || ENV_ASSIGNMENT.is_match(&fields[0])
                    || !CODE_REFERENCE.is_match(value))
        })
    }

    pub(crate) fn denied_path(&self, relative: &str) -> bool {
        let relative = relative.replace('\\', "/");
        if self.contains_secret(&relative) {
            return true;
        }
        let relative = relative.to_ascii_lowercase();
        relative == ".docker/config.json"
            || relative.ends_with("/.docker/config.json")
            || relative.split('/').any(|name| {
                matches!(
                    name,
                    ".env"
                        | ".envrc"
                        | ".git"
                        | "node_modules"
                        | ".ssh"
                        | ".aws"
                        | ".gnupg"
                        | ".npmrc"
                        | ".pypirc"
                        | ".netrc"
                        | ".git-credentials"
                        | "id_rsa"
                        | "id_dsa"
                        | "id_ecdsa"
                        | "id_ed25519"
                        | "id_rsa.pub"
                        | "id_dsa.pub"
                        | "id_ecdsa.pub"
                        | "id_ed25519.pub"
                ) || name.starts_with(".env.")
                    || ["secret", "credential", "password", "passwd"]
                        .iter()
                        .any(|word| name.contains(word))
                    || name.rsplit_once('.').is_some_and(|(_, ext)| {
                        matches!(
                            ext,
                            "pem"
                                | "key"
                                | "p12"
                                | "pfx"
                                | "keystore"
                                | "jks"
                                | "kdbx"
                                | "der"
                                | "crt"
                        )
                    })
            })
    }
}

#[test]
fn synthetic_config_values_are_denied_but_symbol_access_stays_available() {
    let filter = SecretFilter::new(&[]).unwrap();
    let opaque = "aB42".repeat(10);
    for name in [
        "MY_SERVICE_KEY",
        "key",
        "aws_secret_access_key",
        "endpoint_value",
        "password",
    ] {
        for text in [
            format!("{name} = {opaque}"),
            format!("  {name}: {opaque}"),
            format!(r#"{{"{name}":"{opaque}"}}"#),
        ] {
            assert!(filter.contains_secret(&text), "{name}");
        }
    }
    assert!(filter.contains_secret(&format!("sk-proj-\n{opaque}")));
    assert!(filter.contains_secret(&format!("ѕk-proj-{opaque}")));
    assert!(filter.denied_path("config/.envrc"));
    for text in [
        "token: SyntaxKind.Identifier,",
        "key: row.id",
        "// Numeric iterator",
        "const result = values.len();",
    ] {
        assert!(!filter.contains_secret(text));
    }
}
