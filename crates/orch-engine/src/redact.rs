//! Secret detection and redaction (DESIGN §6.4; port of the v4 reference `src/orch/redact.py`).
//!
//! Two methods: token patterns, and registered secrets matched exactly (or by fingerprint).
//! Findings carry a kind, offsets and a truncated sha256 fingerprint, never the secret.
//!
//! The reference's patterns use look-behind and look-ahead, which the `regex` crate does not
//! have (and refactor rule R7 keeps out). Each pattern here is a core regex without them plus
//! the same checks done by hand, run so that the matches are exactly those of Python's
//! `finditer`:
//!
//! - a failed left-boundary or right-side check moves the search one character on, as
//!   Python's scan does when the whole pattern fails at a start;
//! - a bounded run followed by a look-ahead (`{36,251}(?![..])`) matches only when the
//!   greedy run fits the bound and the next character passes, because a shorter run is
//!   always followed by a character of the run's own class;
//! - case-insensitive parts spell out Python's `IGNORECASE` classes: an ASCII letter also
//!   matches `İ`/`ı` (i), `ſ` (s) and `K` (k), and `\s` also matches `\x1c`-`\x1f`.
//!
//! Offsets are byte offsets into the UTF-8 text (the reference counts code points).
//! `\d` follows the `regex` crate's Unicode tables, which may know digits the reference's
//! Python does not. When masking makes two keys of a JSON object equal, `redact_obj` keeps
//! the value the map's key order keeps, not the one of Python's insertion order.

use std::collections::BTreeSet;
use std::sync::{Arc, LazyLock, PoisonError, RwLock};

use regex::{Captures, Regex};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

/// Shortest registered secret accepted; shorter values would mask ordinary text.
pub const MIN_SECRET_LEN: usize = 8;
/// Kind used for a registered secret that matches no pattern.
pub const REGISTERED: &str = "registered";
/// Longest PEM block looked for, in characters (an RSA-8192 key is about 6.5 KB of text).
pub const PEM_MAX_CHARS: usize = 16_384;

/// Mapping keys whose string values are secrets whatever they look like ([`Redactor::redact_obj`]).
///
/// A key matches whole, after lowercasing: usage counters such as `max_tokens` or
/// `input_tokens` are not `token`. The last five are the port's own (secret masking); the
/// reference has the first thirteen.
pub const SENSITIVE_KEYS: [&str; 18] = [
    "authorization",
    "proxy-authorization",
    "x-api-key",
    "x-goog-api-key",
    "api_key",
    "api-key",
    "apikey",
    "access_token",
    "refresh_token",
    "id_token",
    "client_secret",
    "password",
    "secret",
    "aws_secret_access_key",
    "token",
    "private_key",
    "cookie",
    "set-cookie",
];

const RANK_REGISTERED: u8 = 3;

/// Short, log-safe id of a secret: `sha256:` and the first 16 hex digits (64 bits).
#[must_use]
pub fn fingerprint(secret: &str) -> String {
    let digest = Sha256::digest(secret.as_bytes());
    format!("sha256:{}", crate::hex::encode(&digest[..8]))
}

// ------------------------------------------------------------------ pattern pieces

/// `[A-Za-z0-9_\-]`, a token character.
const TOKEN: &str = r"[A-Za-z0-9_\-]";
/// The characters an ASCII letter class gains under Python's `IGNORECASE`.
const CI_EXTRA: &str = "\u{130}\u{131}\u{17f}\u{212a}";
/// Python's `\s`: Unicode white space and the four information separators.
pub const WS: &str = r"[\s\x1c-\x1f]";

/// A literal under Python's `IGNORECASE`.
fn ci(lit: &str) -> String {
    lit.chars()
        .map(|c| match c.to_ascii_lowercase() {
            'i' => "[iI\u{130}\u{131}]".to_string(),
            's' => "[sS\u{17f}]".to_string(),
            'k' => "[kK\u{212a}]".to_string(),
            l if l.is_ascii_lowercase() => format!("[{l}{}]", l.to_ascii_uppercase()),
            _ => regex::escape(&c.to_string()),
        })
        .collect()
}

/// `[A-Za-z0-9\-._~+/]`, an opaque header or field value character.
fn value_class(ignore_case: bool) -> String {
    format!(
        r"[A-Za-z0-9\-._~+/{}]",
        if ignore_case { CI_EXTRA } else { "" }
    )
}

fn is_token(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

fn is_alnum(c: char) -> bool {
    c.is_ascii_alphanumeric()
}

fn is_alnum_ci(c: char) -> bool {
    c.is_ascii_alphanumeric() || CI_EXTRA.contains(c)
}

fn is_alnum_underscore(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// What must hold after the core regex matched at a start.
#[derive(Clone, Copy)]
enum After {
    Nothing,
    /// The next character must not be one of these.
    NotFollowedBy(fn(char) -> bool),
    /// The core ends with a greedy run of `run_len` bytes (ASCII) that must be at most `max`
    /// long, and the next character must not be one of these.
    RunAtMost {
        prefix: usize,
        max: usize,
        not_next: fn(char) -> bool,
    },
    /// Capture group 1 must be exactly `len` characters long.
    GroupExactly(usize),
}

enum Core {
    Regex {
        re: Regex,
        /// The character before the match must not be one of these.
        not_after: Option<fn(char) -> bool>,
        after: After,
    },
    Pem,
}

/// One detection pattern.
pub struct Pattern {
    pub kind: &'static str,
    /// Capture group holding the secret: 0 for the whole match.
    group: usize,
    /// Lower wins when matches overlap and the merged finding needs one kind.
    rank: u8,
    /// Generic patterns only flag values that look random ([`looks_random`]).
    needs_random: bool,
    core: Core,
}

/// One match of a pattern: the whole span and the secret's span.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Span {
    end: usize,
    secret: (usize, usize),
}

fn prev_char(text: &str, at: usize) -> Option<char> {
    text[..at].chars().next_back()
}

fn next_char(text: &str, at: usize) -> Option<char> {
    text[at..].chars().next()
}

impl Pattern {
    fn new(
        kind: &'static str,
        re: &str,
        not_after: Option<fn(char) -> bool>,
        after: After,
    ) -> Self {
        Self {
            kind,
            group: 0,
            rank: 0,
            needs_random: false,
            core: Core::Regex {
                re: Regex::new(re).expect("redact pattern"),
                not_after,
                after,
            },
        }
    }

    const fn rank(mut self, rank: u8) -> Self {
        self.rank = rank;
        self
    }

    const fn group1(mut self, needs_random: bool) -> Self {
        self.group = 1;
        self.needs_random = needs_random;
        self
    }

    /// Every match as Python's `finditer` gives them, in text order.
    ///
    /// The scan stays linear in the text. Python checks its look-behind before the rest of
    /// the pattern; here the core runs first, so when the look-behind fails at `start` the
    /// scan skips the whole run of look-behind characters there: a start inside that run has
    /// one of them before it and fails the same way.
    fn matches(&self, text: &str) -> Vec<Span> {
        let mut out = Vec::new();
        let mut pos = 0;
        let mut pem_end = PemEnd::default();
        while pos <= text.len() {
            let Some((start, step)) = self.match_from(text, pos, &mut pem_end) else {
                break;
            };
            let next = start + next_char(text, start).map_or(1, char::len_utf8);
            pos = match step {
                Step::Match(span) => {
                    out.push(span);
                    if span.end > start { span.end } else { next }
                }
                Step::Fail => next,
                Step::FailBefore(class) => text[start..]
                    .char_indices()
                    .find(|&(_, c)| !class(c))
                    .map_or(text.len() + 1, |(i, _)| start + i)
                    .max(next),
            };
        }
        out
    }

    /// The first start at or after `pos` where the core matches, and whether the whole
    /// pattern holds there.
    fn match_from(&self, text: &str, pos: usize, pem_end: &mut PemEnd) -> Option<(usize, Step)> {
        match &self.core {
            Core::Pem => pem_from(text, pos, pem_end),
            Core::Regex {
                re,
                not_after,
                after,
            } => {
                let caps = re.captures_at(text, pos)?;
                let m = caps.get(0).expect("group 0");
                if let Some(f) = not_after
                    && prev_char(text, m.start()).is_some_and(f)
                {
                    return Some((m.start(), Step::FailBefore(*f)));
                }
                if !after_holds(text, &caps, *after) {
                    return Some((m.start(), Step::Fail));
                }
                let g = caps
                    .get(self.group)
                    .map_or((m.end(), m.end()), |g| (g.start(), g.end()));
                let span = Span {
                    end: m.end(),
                    secret: g,
                };
                Some((m.start(), Step::Match(span)))
            }
        }
    }
}

/// What a pattern does at one start of its core.
#[derive(Clone, Copy)]
enum Step {
    Match(Span),
    /// The pattern fails at this start only.
    Fail,
    /// The look-behind fails: the character before the start is in this class.
    FailBefore(fn(char) -> bool),
}

fn after_holds(text: &str, caps: &Captures<'_>, after: After) -> bool {
    let m = caps.get(0).expect("group 0");
    match after {
        After::Nothing => true,
        After::NotFollowedBy(f) => !next_char(text, m.end()).is_some_and(f),
        After::RunAtMost {
            prefix,
            max,
            not_next,
        } => m.len() - prefix <= max && !next_char(text, m.end()).is_some_and(not_next),
        After::GroupExactly(len) => caps
            .get(1)
            .is_some_and(|g| g.as_str().chars().count() == len),
    }
}

static PEM_HEAD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY-----").expect("pem"));
static PEM_END: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"-----END (?:[A-Z0-9]+ )*PRIVATE KEY-----").expect("pem"));
/// The head and, failing an END line, the base64-looking lines after it. Inside JSON text the
/// line breaks are the two characters `\n`.
static PEM_LINES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY-----(?:(?:{WS}|\\[rn])*[A-Za-z0-9+/=:,\- ]{{16,}})*"
    ))
    .expect("pem")
});

/// The first END line at or after some offset, kept across the heads of one scan so that
/// many heads before one far END line do not each search the rest of the text.
#[derive(Default)]
struct PemEnd {
    /// The offset searched from and the first END match (start, end) at or after it.
    found: Option<(usize, Option<(usize, usize)>)>,
}

impl PemEnd {
    fn first_at(&mut self, text: &str, at: usize) -> Option<(usize, usize)> {
        // A match found from an earlier offset that still starts at or after `at` is also
        // the first one from `at`: nothing matched between the two.
        if let Some((from, hit)) = self.found
            && from <= at
            && hit.is_none_or(|(s, _)| s >= at)
        {
            return hit;
        }
        let hit = PEM_END.find_at(text, at).map(|m| (m.start(), m.end()));
        self.found = Some((at, hit));
        hit
    }
}

/// `HEAD(?:[\s\S]{0,PEM_MAX_CHARS}?END|LINES)`: the whole block when an END line starts
/// within reach of the head, else the head and the lines after it.
fn pem_from(text: &str, pos: usize, pem_end: &mut PemEnd) -> Option<(usize, Step)> {
    let head = PEM_HEAD.find_at(text, pos)?;
    let start = head.start();
    if let Some((end_start, end_end)) = pem_end.first_at(text, head.end())
        && within_chars(&text[head.end()..end_start], PEM_MAX_CHARS)
    {
        let span = Span {
            end: end_end,
            secret: (start, end_end),
        };
        return Some((start, Step::Match(span)));
    }
    let lines = PEM_LINES.find_at(text, start)?;
    debug_assert_eq!(lines.start(), start);
    let span = Span {
        end: lines.end(),
        secret: (start, lines.end()),
    };
    Some((start, Step::Match(span)))
}

/// Whether `s` has at most `max` characters, looking at no more than `max + 1` of them.
fn within_chars(s: &str, max: usize) -> bool {
    s.len() <= max || s.chars().nth(max).is_none()
}

/// The reference's `PATTERNS`, in its order, then the port's own two (secret masking): URL
/// passwords and JSON web tokens.
pub static PATTERNS: LazyLock<Vec<Pattern>> = LazyLock::new(|| {
    let t = TOKEN;
    let not_token = Some(is_token as fn(char) -> bool);
    let value_ci = value_class(true);
    let value = value_class(false);
    let aws_class = format!("[A-Za-z0-9/+{CI_EXTRA}]");
    vec![
        // Anthropic. oat/ort are OAuth (setup-token) tokens; api/admin are API keys.
        Pattern::new(
            "anthropic_oauth_token",
            &format!(r"sk-ant-o(?:at|rt)\d{{2}}-{t}{{20,}}"),
            not_token,
            After::Nothing,
        ),
        Pattern::new(
            "anthropic_api_key",
            &format!(r"sk-ant-(?:api|admin)\d{{2}}-{t}{{20,}}"),
            not_token,
            After::Nothing,
        ),
        Pattern::new(
            "anthropic_key",
            &format!(r"sk-ant-{t}{{20,}}"),
            not_token,
            After::Nothing,
        )
        .rank(1),
        // OpenAI.
        Pattern::new(
            "openai_project_key",
            &format!(r"sk-proj-{t}{{20,}}"),
            not_token,
            After::Nothing,
        ),
        Pattern::new(
            "openai_service_account_key",
            &format!(r"sk-svcacct-{t}{{20,}}"),
            not_token,
            After::Nothing,
        ),
        Pattern::new(
            "openai_admin_key",
            &format!(r"sk-admin-{t}{{20,}}"),
            not_token,
            After::Nothing,
        ),
        // Legacy OpenAI keys embed base64("OpenAI") = "T3BlbkFJ".
        Pattern::new(
            "openai_key",
            r"sk-[A-Za-z0-9]{20}T3BlbkFJ[A-Za-z0-9]{20}",
            not_token,
            After::NotFollowedBy(is_alnum),
        )
        .rank(1),
        // Hugging Face user access tokens: hf_ + 34 base62 characters today.
        Pattern::new(
            "huggingface_token",
            r"hf_[A-Za-z0-9]{30,}",
            not_token,
            After::RunAtMost {
                prefix: 3,
                max: 64,
                not_next: is_alnum_underscore,
            },
        ),
        // GitHub: classic (ghp_), OAuth (gho_), user-to-server (ghu_), server (ghs_), refresh.
        Pattern::new(
            "github_token",
            r"gh[pousr]_[A-Za-z0-9]{36,}",
            not_token,
            After::RunAtMost {
                prefix: 4,
                max: 251,
                not_next: is_alnum_underscore,
            },
        ),
        Pattern::new(
            "github_pat",
            r"github_pat_[A-Za-z0-9]{20,}_[A-Za-z0-9]{40,}",
            not_token,
            After::Nothing,
        ),
        // AWS access key id (long-term AKIA, temporary ASIA): 20 characters.
        Pattern::new(
            "aws_access_key_id",
            r"(?:AKIA|ASIA)[A-Z0-9]{16}",
            Some(is_alnum),
            After::NotFollowedBy(is_alnum),
        ),
        // AWS secret access key in a credentials file, env line or JSON.
        Pattern::new(
            "aws_secret_access_key",
            &format!(
                r#"{}["']?{WS}*[:=]{WS}*["']?({aws_class}{{40,}})"#,
                ci("aws_secret_access_key")
            ),
            None,
            After::GroupExactly(40),
        )
        .group1(false)
        .rank(1),
        // PEM private key (any key type): the whole block.
        Pattern {
            kind: "private_key",
            group: 0,
            rank: 0,
            needs_random: false,
            core: Core::Pem,
        },
        // Google / Gemini API key: AIza + 35 characters.
        Pattern::new(
            "google_api_key",
            &format!(r"AIza{t}{{35}}"),
            not_token,
            After::NotFollowedBy(is_token),
        ),
        // Google OAuth access token. Dots may appear inside, never at the end.
        Pattern::new(
            "google_access_token",
            &format!(r"ya29\.{t}{{20,}}(?:\.{t}+)*"),
            Some(|c: char| is_token(c) || c == '.'),
            After::Nothing,
        ),
        // Google OAuth refresh token.
        Pattern::new(
            "google_refresh_token",
            &format!(r"1//0{t}{{30,}}"),
            Some(|c: char| is_alnum_underscore(c) || c == '/'),
            After::Nothing,
        ),
        // Authorization header (HTTP or JSON text), any scheme.
        Pattern::new(
            "authorization_header",
            &format!(
                r#"(?:{})?{}["']?{WS}*[:=]{WS}*["']?(?:(?:{}|{}|{}){WS}+)?({value_ci}{{16,}}=*)"#,
                ci("proxy-"),
                ci("authorization"),
                ci("bearer"),
                ci("basic"),
                ci("token"),
            ),
            Some(is_alnum_ci),
            After::Nothing,
        )
        .group1(true)
        .rank(2),
        // "Bearer <token>" on its own.
        Pattern::new(
            "bearer_token",
            &format!(r"{}{WS}+({value}{{20,}}=*)", ci("bearer")),
            Some(is_alnum),
            After::Nothing,
        )
        .group1(true)
        .rank(2),
        // key=value / "key": "value" with a secret-bearing name.
        Pattern::new(
            "secret_field",
            &format!(
                r#"(?:{}|{}|{}[_-]?{}|{}[_-]?{}|{}[_-]?{}|{}[_-]?{}|{}[_-]?{}|{})["']?{WS}*[:=]{WS}*["']?({value_ci}{{16,}}=*)"#,
                ci("x-api-key"),
                ci("x-goog-api-key"),
                ci("api"),
                ci("key"),
                ci("access"),
                ci("token"),
                ci("refresh"),
                ci("token"),
                ci("id"),
                ci("token"),
                ci("client"),
                ci("secret"),
                ci("password"),
            ),
            Some(is_alnum_ci),
            After::Nothing,
        )
        .group1(true)
        .rank(2),
        // The password of a URL's user info (scheme://user:password@host), when it looks
        // random: placeholders such as `user:password@` in examples stay.
        Pattern::new(
            "url_password",
            r#"[A-Za-z][A-Za-z0-9+.\-]*://[^\s:/?#@\[\]"'<>\\]*:([^\s/?#@\[\]"'<>\\]+)@"#,
            None,
            After::Nothing,
        )
        .group1(true)
        .rank(2),
        // JSON web token: base64url header and payload, both JSON objects (`eyJ` is `{"`),
        // and the signature, which an unsigned token leaves empty.
        Pattern::new(
            "jwt",
            &format!(r"eyJ{t}{{8,}}\.eyJ{t}{{8,}}\.{t}*"),
            not_token,
            After::Nothing,
        ),
    ]
});

/// True when `value` has a long segment with scattered digits or dense mixed case. Keeps the
/// generic patterns off identifiers such as `settings.ANTHROPIC_API_KEY` while base62 and
/// base64 tokens still match.
#[must_use]
pub fn looks_random(value: &str) -> bool {
    for seg in value.split(|c: char| !c.is_ascii_alphanumeric()) {
        if seg.len() < 12 {
            continue;
        }
        let digit_runs = seg
            .as_bytes()
            .split(|b| !b.is_ascii_digit())
            .filter(|r| !r.is_empty())
            .count();
        if digit_runs >= 2 {
            return true;
        }
        let letters = seg.bytes().filter(u8::is_ascii_alphabetic).count();
        if letters >= 12 {
            let upper = seg.bytes().filter(u8::is_ascii_uppercase).count();
            #[allow(clippy::cast_precision_loss)] // both counts are far below 2^52
            let share = upper as f64 / letters as f64;
            if (0.3..=0.8).contains(&share) {
                return true;
            }
        }
    }
    false
}

/// One secret found in a text. Holds no secret material.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    pub kind: &'static str,
    /// Byte offsets into the text.
    pub start: usize,
    pub end: usize,
    /// [`fingerprint`] of the matched text.
    pub fingerprint: String,
    /// The match is a registered secret (exact value or known fingerprint).
    pub registered: bool,
}

#[derive(Clone, Copy)]
struct Hit {
    start: usize,
    end: usize,
    rank: u8,
    kind: &'static str,
    registered: bool,
}

/// A registered secret shorter than [`MIN_SECRET_LEN`]. The value is never in the error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortSecret;

impl std::fmt::Display for ShortSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "registered secret shorter than {MIN_SECRET_LEN} characters"
        )
    }
}

impl std::error::Error for ShortSecret {}

/// Finds and masks secrets. Never logs or returns a secret value.
pub struct Redactor {
    known: Option<Regex>,
    known_count: usize,
    known_fps: std::collections::BTreeSet<String>,
}

impl std::fmt::Debug for Redactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Redactor(known_secrets=<{}>, patterns={})",
            self.known_count,
            PATTERNS.len()
        )
    }
}

/// The pattern-only redactor.
pub static DEFAULT: LazyLock<Redactor> =
    LazyLock::new(|| Redactor::new([], []).expect("no secrets"));

/// What this process masks: the patterns and the person's kept values that [`register`] was
/// given, with those values.
static CURRENT: LazyLock<RwLock<(BTreeSet<String>, Arc<Redactor>)>> = LazyLock::new(|| {
    let patterns = Redactor::new([], []).expect("no secrets");
    RwLock::new((BTreeSet::new(), Arc::new(patterns)))
});

/// Mask `secrets` too from now on, in whatever this process writes or shows (§6.4), beside
/// those registered before: a value that was replaced can still be valid. One too short to be
/// told from ordinary text is left out.
pub fn register<'a>(secrets: impl IntoIterator<Item = &'a str>) {
    let mut current = CURRENT.write().unwrap_or_else(PoisonError::into_inner);
    let (kept, redactor) = &mut *current;
    let before = kept.len();
    kept.extend(
        secrets
            .into_iter()
            .filter(|s| s.chars().count() >= MIN_SECRET_LEN)
            .map(str::to_owned),
    );
    if kept.len() > before
        && let Ok(all) = Redactor::new(kept.iter().map(String::as_str), [])
    {
        *redactor = Arc::new(all);
    }
}

/// The redactor in force now.
#[must_use]
pub fn current() -> Arc<Redactor> {
    let current = CURRENT.read().unwrap_or_else(PoisonError::into_inner);
    Arc::clone(&current.1)
}

impl Redactor {
    /// A redactor that also masks `known_secrets` exactly and any match whose fingerprint is
    /// in `known_fingerprints`.
    ///
    /// # Errors
    /// A registered secret shorter than [`MIN_SECRET_LEN`] characters.
    pub fn new<'a>(
        known_secrets: impl IntoIterator<Item = &'a str>,
        known_fingerprints: impl IntoIterator<Item = String>,
    ) -> Result<Self, ShortSecret> {
        let mut secrets: Vec<&str> = known_secrets
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect();
        secrets.sort_unstable();
        secrets.dedup();
        if secrets.iter().any(|s| s.chars().count() < MIN_SECRET_LEN) {
            return Err(ShortSecret);
        }
        // Longest first, so a secret that contains another wins at the same start.
        secrets.sort_by_key(|s| std::cmp::Reverse(s.chars().count()));
        let known = (!secrets.is_empty()).then(|| {
            let alt: Vec<String> = secrets.iter().map(|s| regex::escape(s)).collect();
            regex::RegexBuilder::new(&alt.join("|"))
                .size_limit(1 << 28)
                .build()
                .expect("escaped secrets")
        });
        let mut known_fps: std::collections::BTreeSet<String> =
            known_fingerprints.into_iter().collect();
        known_fps.extend(secrets.iter().map(|s| fingerprint(s)));
        Ok(Self {
            known,
            known_count: secrets.len(),
            known_fps,
        })
    }

    fn hits(&self, text: &str) -> Vec<Hit> {
        let mut hits = Vec::new();
        if let Some(re) = &self.known {
            for m in re.find_iter(text) {
                hits.push(Hit {
                    start: m.start(),
                    end: m.end(),
                    rank: RANK_REGISTERED,
                    kind: REGISTERED,
                    registered: true,
                });
            }
        }
        for p in PATTERNS.iter() {
            for span in p.matches(text) {
                let (start, end) = span.secret;
                if start == end || (p.needs_random && !looks_random(&text[start..end])) {
                    continue;
                }
                let registered = !self.known_fps.is_empty()
                    && self.known_fps.contains(&fingerprint(&text[start..end]));
                hits.push(Hit {
                    start,
                    end,
                    rank: p.rank,
                    kind: p.kind,
                    registered,
                });
            }
        }
        hits
    }

    /// Non-overlapping findings in text order. Overlapping hits merge into one span.
    #[must_use]
    pub fn find(&self, text: &str) -> Vec<Finding> {
        let mut hits = self.hits(text);
        hits.sort_by_key(|h| (h.start, std::cmp::Reverse(h.end)));
        let mut findings = Vec::new();
        let mut group: Vec<Hit> = Vec::new();
        let mut end = 0usize;
        let flush = |group: &[Hit], end: usize, findings: &mut Vec<Finding>| {
            let Some(first) = group.first() else {
                return;
            };
            let start = first.start;
            // The first of the lowest rank, as Python's min().
            let best = group
                .iter()
                .fold(first, |b, g| if g.rank < b.rank { g } else { b });
            let fp = fingerprint(&text[start..end]);
            let registered = group.iter().any(|g| g.registered) || self.known_fps.contains(&fp);
            findings.push(Finding {
                kind: best.kind,
                start,
                end,
                fingerprint: fp,
                registered,
            });
        };
        for h in hits {
            if !group.is_empty() && h.start < end {
                end = end.max(h.end);
                group.push(h);
                continue;
            }
            flush(&group, end, &mut findings);
            group = vec![h];
            end = h.end;
        }
        flush(&group, end, &mut findings);
        findings
    }

    /// Whether any secret value or fingerprint was registered on this redactor.
    #[must_use]
    pub fn has_secrets(&self) -> bool {
        self.known.is_some() || !self.known_fps.is_empty()
    }

    /// Whether `text` contains a registered secret (exact value or registered
    /// fingerprint), ignoring unregistered pattern-only matches.
    #[must_use]
    pub fn has_registered(&self, text: &str) -> bool {
        if !self.has_secrets() {
            return false;
        }
        if self.known.as_ref().is_some_and(|re| re.is_match(text)) {
            return true;
        }
        self.find(text).iter().any(|f| f.registered)
    }

    /// Replaces every finding with `[REDACTED:<kind>]`.
    #[must_use]
    pub fn redact(&self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut pos = 0;
        for f in self.find(text) {
            out.push_str(&text[pos..f.start]);
            out.push_str("[REDACTED:");
            out.push_str(f.kind);
            out.push(']');
            pos = f.end;
        }
        out.push_str(&text[pos..]);
        out
    }

    /// A redacted copy of a JSON value. String values under a key in [`SENSITIVE_KEYS`] are
    /// masked whole even when no pattern matches.
    #[must_use]
    pub fn redact_obj(&self, obj: &Value) -> Value {
        match obj {
            Value::String(s) => Value::String(self.redact(s)),
            Value::Object(map) => {
                let mut out = Map::new();
                for (k, v) in map {
                    out.insert(self.redact(k), self.redact_value(k, v));
                }
                Value::Object(out)
            }
            Value::Array(items) => Value::Array(items.iter().map(|v| self.redact_obj(v)).collect()),
            other => other.clone(),
        }
    }

    fn redact_value(&self, key: &str, value: &Value) -> Value {
        let redacted = self.redact_obj(value);
        // Secret masking: a pattern that matched only part of the value leaves the rest of
        // it, which may be the rest of the secret, so the value is masked whole unless one
        // pattern already masked all of it (the reference keeps a partly masked value).
        if let (Value::String(s), Value::String(r)) = (value, &redacted)
            && SENSITIVE_KEYS.contains(&key.to_lowercase().as_str())
            && s.chars().count() >= MIN_SECRET_LEN
            && !is_redaction_marker(s)
            && !is_redaction_marker(r)
        {
            return Value::String("[REDACTED:sensitive_field]".into());
        }
        redacted
    }
}

/// `^\[REDACTED:[a-z_]+\]$` as Python reads it: `$` also matches before a final newline.
fn is_redaction_marker(s: &str) -> bool {
    let s = s.strip_suffix('\n').unwrap_or(s);
    s.strip_prefix("[REDACTED:")
        .and_then(|r| r.strip_suffix(']'))
        .is_some_and(|k| !k.is_empty() && k.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'))
}

/// The findings of the redactor in force.
#[must_use]
pub fn find(text: &str) -> Vec<Finding> {
    current().find(text)
}

/// The redaction of the redactor in force.
#[must_use]
pub fn redact(text: &str) -> String {
    current().redact(text)
}

/// The redaction of a JSON value by the redactor in force.
#[must_use]
pub fn redact_obj(obj: &Value) -> Value {
    current().redact_obj(obj)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_known_shapes() {
        let key = format!("sk-ant-api03-{}", "A1b2C3d4".repeat(4));
        assert_eq!(
            redact(&format!("key={key} done")),
            "key=[REDACTED:anthropic_api_key] done"
        );
        // Inside a longer token: not a key.
        assert_eq!(redact(&format!("x{key}")), format!("x{key}"));
        let gh = format!("ghp_{}", "a".repeat(36));
        assert_eq!(redact(&gh), "[REDACTED:github_token]");
        assert_eq!(redact(&format!("{gh}_")), format!("{gh}_"));
        assert_eq!(
            redact(&format!("ghp_{}", "a".repeat(252))),
            format!("ghp_{}", "a".repeat(252))
        );
        assert_eq!(
            redact("AKIAABCDEFGHIJKLMNOP"),
            "[REDACTED:aws_access_key_id]"
        );
        assert_eq!(redact("AKIAABCDEFGHIJKLMNOPQ"), "AKIAABCDEFGHIJKLMNOPQ");
    }

    /// The registered values are the process's, so no other test may use this one.
    #[test]
    fn a_registered_value_is_masked_wherever_text_is_cleaned() {
        let kept = "https://hooks.example/T0/only-in-this-test";
        assert!(find(kept).is_empty());
        register([kept, "short"]);
        assert_eq!(
            redact(&format!("at {kept} now")),
            "at [REDACTED:registered] now"
        );
        assert_eq!(redact("a short text"), "a short text");
        assert!(!crate::clean::clean_text(kept).contains("only-in"));
        let mut peek = crate::uxview::peek::PeekStore::new();
        assert!(peek.start_attempt("A1", "C00001", None));
        peek.record_raw_chunk("A1", &format!("{kept}\n"));
        let raw = format!("{:?}", peek.raw_log_page("A1", 0));
        assert!(
            raw.contains("REDACTED") && !raw.contains("only-in"),
            "{raw}"
        );
        // A look that could not read it takes nothing away.
        register([]);
        assert_eq!(redact(kept), "[REDACTED:registered]");
    }

    #[test]
    fn has_registered_ignores_unregistered_pattern_examples() {
        let example = format!("sk-ant-api03-{}", "A1b2C3d4".repeat(4));
        let empty = Redactor::new([], []).unwrap();
        assert!(!empty.has_secrets());
        assert!(!empty.has_registered(&example));
        assert!(!empty.has_registered("AKIAABCDEFGHIJKLMNOP"));

        let live = Redactor::new(["live-secret-token-1234"], []).unwrap();
        assert!(live.has_secrets());
        assert!(!live.has_registered(&example));
        assert!(live.has_registered("leaked live-secret-token-1234 here"));

        let by_fp = Redactor::new([], [fingerprint(&example)]).unwrap();
        assert!(by_fp.has_registered(&format!("token={example}")));
        assert!(!by_fp.has_registered("AKIAABCDEFGHIJKLMNOP"));
    }

    #[test]
    fn generic_fields_need_random_values() {
        assert_eq!(
            redact("api_key = settings.ANTHROPIC_API_KEY"),
            "api_key = settings.ANTHROPIC_API_KEY"
        );
        assert_eq!(
            redact("api_key=Zx8qL2mN5pR7tV9wY3bC"),
            "api_key=[REDACTED:secret_field]"
        );
        // Python's IGNORECASE: the long s and the Kelvin sign are letters of the field name.
        assert_eq!(
            redact("api_\u{212a}ey=Zx8qL2mN5pR7tV9wY3bC"),
            "api_\u{212a}ey=[REDACTED:secret_field]"
        );
    }

    #[test]
    fn pem_blocks() {
        let block = "-----BEGIN RSA PRIVATE KEY-----\nMIIabc\n-----END RSA PRIVATE KEY-----";
        assert_eq!(
            redact(&format!("a {block} b")),
            "a [REDACTED:private_key] b"
        );
        let open = "-----BEGIN PRIVATE KEY-----\\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASC\\nxyz";
        assert_eq!(redact(open), "[REDACTED:private_key]\\nxyz");
    }

    #[test]
    fn failing_look_behind_runs_scan_in_linear_time() {
        // Each prefix sits right after a token character, so every candidate fails its
        // look-behind; a rescan from each one made this quadratic.
        let runs = [
            format!("x{}", "sk-ant-".repeat(40_000)),
            format!("a{}", format!("ya29.{}.", "A".repeat(20)).repeat(8_000)),
        ];
        for text in &runs {
            let started = std::time::Instant::now();
            assert!(find(text).is_empty());
            assert!(
                started.elapsed() < std::time::Duration::from_secs(2),
                "{}",
                text.len()
            );
        }
    }

    #[test]
    fn registered_secrets_and_objects() {
        assert_eq!(Redactor::new(["short"], []).unwrap_err(), ShortSecret);
        let r = Redactor::new(["hunter2hunter2"], []).unwrap();
        let f = r.find("pw hunter2hunter2!");
        assert_eq!(
            (f[0].kind, f[0].start, f[0].end, f[0].registered),
            (REGISTERED, 3, 17, true)
        );
        assert_eq!(f[0].fingerprint, fingerprint("hunter2hunter2"));
        assert!(format!("{r:?}").contains("<1>"));
        let v = serde_json::json!({"Password": "plainvalue", "note": ["x", {"secret": "short"}], "n": 1});
        let out = redact_obj(&v);
        assert_eq!(out["Password"], "[REDACTED:sensitive_field]");
        assert_eq!(out["note"][1]["secret"], "short");
        assert_eq!(out["n"], 1);
        assert!(is_redaction_marker("[REDACTED:x_y]\n"));
        assert!(!is_redaction_marker("[REDACTED:]"));
    }

    #[test]
    fn a_sensitive_value_with_a_partial_match_is_masked_whole() {
        let gh = format!("ghp_{}", "a1B2".repeat(9));
        let v = serde_json::json!({
            "Authorization": format!("{gh} plus-the-rest-of-it"),
            "api_key": gh,
        });
        let out = redact_obj(&v);
        assert_eq!(out["Authorization"], "[REDACTED:sensitive_field]");
        // A value a pattern masks whole keeps the pattern's kind.
        assert_eq!(out["api_key"], "[REDACTED:github_token]");
        let r = Redactor::new(["hunter2hunter2"], []).unwrap();
        let out = r.redact_obj(&serde_json::json!({"password": "hunter2hunter2 and more"}));
        assert_eq!(out["password"], "[REDACTED:sensitive_field]");
    }

    #[test]
    fn token_cookie_private_key_and_aws_secret_keys_are_sensitive() {
        let v = serde_json::json!({
            "token": "plainvalue",
            "Cookie": "session=plainvalue",
            "set-cookie": "id=plainvalue; Path=/",
            "private_key": "plain value here",
            "AWS_SECRET_ACCESS_KEY": "plainvalue",
        });
        let out = redact_obj(&v);
        for key in v.as_object().unwrap().keys() {
            assert_eq!(out[key], "[REDACTED:sensitive_field]", "{key}");
        }
    }

    #[test]
    fn usage_counters_are_not_sensitive() {
        // Keys match whole (after lowercasing), so names that contain "token" stay.
        let v = serde_json::json!({
            "tokens_in": 1200,
            "tokens_out": 340,
            "input_tokens": "12345678",
            "output_tokens": 20,
            "max_tokens": "40960000",
            "cache_read_tokens": 0,
            "token_count": "12345678",
            "tokens": "a list of words",
            "usage": {"input_tokens": 100, "total_tokens": "123456789"},
        });
        assert_eq!(redact_obj(&v), v);
    }

    #[test]
    fn url_passwords() {
        let pw = "Zx8qL2mN5pR7tV9wY3bC";
        assert_eq!(
            redact(&format!("remote https://bob:{pw}@git.example.com/r.git")),
            "remote https://bob:[REDACTED:url_password]@git.example.com/r.git"
        );
        assert_eq!(
            redact(&format!("redis://:{pw}@cache:6379/0")),
            "redis://:[REDACTED:url_password]@cache:6379/0"
        );
        // Placeholders, a user without a password and a port are not secrets.
        for plain in [
            "postgres://user:password@localhost:5432/app",
            "ssh://git@github.com/org/repo.git",
            "https://example.com:8443/path?q=1",
        ] {
            assert_eq!(redact(plain), plain);
        }
    }

    #[test]
    fn json_web_tokens() {
        let part = |s: &str| s.repeat(4);
        let jwt = format!("eyJ{}.eyJ{}.{}", part("hbGc"), part("zdWI"), part("Sf_x-"));
        assert_eq!(
            redact(&format!("cookie: id={jwt}; Path=/")),
            "cookie: id=[REDACTED:jwt]; Path=/"
        );
        // Inside a longer token: not a token on its own.
        assert_eq!(redact(&format!("x{jwt}")), format!("x{jwt}"));
    }
}
