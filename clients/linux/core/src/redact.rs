//! Mirrors src/redact.rs. The Linux client is also built on its own. Removes
//! passwords, tokens, addresses, host and user names, home folders. What helps with a
//! problem stays: versions, sizes, times, ports, module paths.
//!
//! web/src/redact.ts does the same for the viewer's part, rule by rule, and both must pass
//! tests/fixtures/redact.json. When in doubt a rule takes too much rather than too little.

type Text = [char];
/// Looks at one position: where the match ends and what goes in its place.
type Rule = fn(&Text, usize) -> Option<(usize, String)>;

/// Words whose value is always private, whatever it looks like.
const SECRET: [&str; 11] = [
    "password",
    "passwd",
    "passphrase",
    "pwd",
    "token",
    "secret",
    "credential",
    "credentials",
    "apikey",
    "api_key",
    "api-key",
];
/// Words that also have harmless meanings: only `word=value` and `"word":"value"` count.
const MAYBE: [&str; 7] = [
    "key",
    "session",
    "sid",
    "ticket",
    "auth",
    "nonce",
    "signature",
];
/// Last parts of a host name written without a scheme.
const DOMAINS: [&str; 25] = [
    "local",
    "lan",
    "home",
    "internal",
    "intranet",
    "corp",
    "localdomain",
    "arpa",
    "box",
    "com",
    "net",
    "org",
    "io",
    "dev",
    "me",
    "eu",
    "de",
    "uk",
    "fr",
    "nl",
    "ca",
    "au",
    "cloud",
    "xyz",
    "info",
];
/// Folders everyone has, so they say nothing about this user.
const FOLDERS: [&str; 10] = [
    "Desktop",
    "Documents",
    "Downloads",
    "Movies",
    "Music",
    "Pictures",
    "Public",
    "Videos",
    "Library",
    "AppData",
];
/// Capitalised words before an 's that aren't somebody's name.
const NOT_PEOPLE: [&str; 11] = [
    "Apple",
    "Chrome",
    "Firefox",
    "It",
    "Let",
    "Linux",
    "Mac",
    "PipeWire",
    "PulseAudio",
    "That",
    "Windows",
];

/// What the name of a JSON field says about its value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Field {
    Plain,
    Maybe,
    Secret,
}

/// The lists above, for values the rules for a line of text can't follow: lists and objects.
pub(crate) fn field(name: &str) -> Field {
    let name = name.to_lowercase();
    let is = |word: &str| {
        name.ends_with(word) || name.strip_suffix('s').is_some_and(|n| n.ends_with(word))
    };
    if is("authorization") || is("cookie") || SECRET.iter().any(|s| is(s)) {
        Field::Secret
    } else if MAYBE.iter().any(|s| is(s)) {
        Field::Maybe
    } else {
        Field::Plain
    }
}

/// `line` without passwords, tokens, addresses, host and user names or home folders.
/// `names` are this machine's own host and user names, taken out wherever they stand as a
/// word of their own.
pub fn redact(line: &str, names: &[String]) -> String {
    line.split('\n')
        .map(|l| one(l, names))
        .collect::<Vec<_>>()
        .join("\n")
}

fn one(line: &str, names: &[String]) -> String {
    let mut t: Vec<char> = files(line).chars().collect();
    for rule in [url as Rule, secret, address] {
        t = replace(&t, rule);
    }
    let mut names: Vec<Vec<String>> = names
        .iter()
        .map(|n| n.trim())
        // Taking these out would hide more than it protects.
        .filter(|n| {
            n.chars().count() > 1
                && !n.chars().all(|c| c.is_ascii_digit())
                && !["voxl", "root", "localhost"].contains(&n.to_lowercase().as_str())
        })
        .map(|n| n.chars().map(fold).collect())
        .collect();
    // "connor-pc" before "connor".
    names.sort_by_key(|n| std::cmp::Reverse(n.len()));
    for name in &names {
        t = replace(&t, |t, i| named(t, i, name));
    }
    for rule in [home as Rule, opaque, account, host, owner] {
        t = replace(&t, rule);
    }
    t.into_iter().collect()
}

fn replace(t: &Text, rule: impl Fn(&Text, usize) -> Option<(usize, String)>) -> Vec<char> {
    let mut out = Vec::with_capacity(t.len());
    let mut i = 0;
    while i < t.len() {
        match rule(t, i) {
            Some((end, with)) => {
                out.extend(with.chars());
                i = end;
            }
            None => {
                out.push(t[i]);
                i += 1;
            }
        }
    }
    out
}

fn at(t: &Text, i: usize) -> char {
    t.get(i).copied().unwrap_or('\0')
}
fn before(t: &Text, i: usize) -> char {
    if i == 0 { '\0' } else { t[i - 1] }
}
fn text(t: &Text) -> String {
    t.iter().collect()
}
fn lower(t: &Text) -> String {
    t.iter().map(|c| c.to_ascii_lowercase()).collect()
}
fn fold(c: char) -> String {
    c.to_lowercase().collect()
}
/// The end of the run from `i` of characters that satisfy `f`.
fn run(t: &Text, mut i: usize, f: impl Fn(char) -> bool) -> usize {
    while i < t.len() && f(t[i]) {
        i += 1;
    }
    i
}
fn alnum(c: char) -> bool {
    c.is_alphanumeric()
}
fn word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}
fn blank(c: char) -> bool {
    c == ' ' || c == '\t'
}
fn slash(c: char) -> bool {
    c == '/' || c == '\\'
}
fn quote(c: char) -> bool {
    matches!(c, '"' | '\'' | '`')
}
fn starts(t: &Text, i: usize, s: &str) -> bool {
    s.chars().enumerate().all(|(n, c)| at(t, i + n) == c)
}
/// Steps back over punctuation that belongs to the sentence, not to the value.
fn unpunctuated(t: &Text, start: usize, mut end: usize) -> usize {
    while end > start && matches!(t[end - 1], ';' | ',' | '.' | ':' | ')' | ']' | '}') {
        end -= 1;
    }
    end
}
/// The end of an unquoted value: values may hold any punctuation, so only a space ends one.
fn value(t: &Text, start: usize) -> usize {
    let end = run(t, start, |c| !c.is_whitespace());
    let mut trimmed = end;
    loop {
        trimmed = unpunctuated(t, start, trimmed);
        if trimmed == start || !quote(t[trimmed - 1]) {
            break;
        }
        trimmed -= 1;
    }
    if trimmed > start { trimmed } else { end }
}

/// The names of files people send are theirs; they may hold spaces, so the message says
/// where they end.
fn files(line: &str) -> String {
    for (start, end) in [("uploaded ", " ("), ("zipping ", ": ")] {
        if let Some(i) = line.find(start).map(|i| i + start.len())
            && let Some(n) = line[i..].rfind(end)
        {
            let path = &line[i..i + n];
            if path.contains(['/', '\\']) {
                return format!("{}<path>{}", &line[..i], &line[i + n..]);
            }
        }
    }
    line.to_string()
}

/// `://user:password@host:port/path?query#hash`: the port and path stay.
fn url(t: &Text, i: usize) -> Option<(usize, String)> {
    if !starts(t, i, "://") || !alnum(before(t, i)) {
        return None;
    }
    let start = i + 3;
    let stop = |c: char| c.is_whitespace() || matches!(c, '/' | '?' | '#' | '\\' | '"');
    let mut j = run(t, start, |c| !stop(c));
    let mut out = String::from("://");
    let from = match t[start..j].iter().rposition(|&c| c == '@') {
        Some(n) => {
            out.push_str("<secret>@");
            start + n + 1
        }
        None => start,
    };
    if at(t, from) == '[' || at(t, from) == '<' {
        out.push_str(&text(&t[from..j]));
    } else if let Some(port) = bare_ipv6(&t[from..j]) {
        let port = from + port;
        out += &format!("[{}]{}", text(&t[from..port]), text(&t[port..j]));
    } else {
        let end = run(t, from, |c| alnum(c) || matches!(c, '.' | '-' | '_' | '%'));
        let name = lower(&t[from..end]);
        // Addresses are left for the rule that says what kind they are.
        let keep = name == "localhost" || name.chars().all(|c| c.is_ascii_digit() || c == '.');
        out.push_str(if keep { &name } else { "<host>" });
        j = end;
    }
    let path = run(t, j, |c| {
        !c.is_whitespace() && !quote(c) && c != '?' && c != '#'
    });
    out.push_str(&text(&t[j..path]));
    j = path;
    if matches!(at(t, j), '?' | '#') && j + 1 < t.len() && !t[j + 1].is_whitespace() {
        out.push(t[j]);
        out.push_str("<query>");
        j = run(t, j + 1, |c| !c.is_whitespace() && c != '"');
        j = unpunctuated(t, path + 1, j).max(path + 1);
    }
    Some((j, out))
}

/// "listening on http://fd12::7:6901" lacks the brackets: where its port starts.
fn bare_ipv6(t: &Text) -> Option<usize> {
    let end = run(t, 0, |c| c.is_ascii_hexdigit() || c == ':' || c == '.');
    let port = t.iter().rposition(|&c| c == ':')?;
    let colons = t.iter().filter(|&&c| c == ':').count();
    (colons > 2 && (end == t.len() || t[end] == '%')).then_some(port)
}

/// The value after a word such as `password`, `?token=` or `Authorization:`.
fn secret(t: &Text, i: usize) -> Option<(usize, String)> {
    if !word(t[i]) || word(before(t, i)) {
        return None;
    }
    let end = run(t, i, word);
    let name = lower(&t[i..end]);
    let hide = |from: usize, to: usize| {
        (to > from).then(|| (to, format!("{}<secret>", text(&t[i..from]))))
    };
    let spaced = run(t, end, blank);
    if spaced > end && (name == "bearer" || name == "basic") {
        let to = value(t, spaced);
        // Bearer tokens can be short or entirely lowercase. Leave ordinary
        // descriptions of Basic authentication alone.
        if name == "basic"
            && matches!(
                lower(&t[spaced..to]).as_str(),
                "auth" | "authentication" | "login"
            )
        {
            return None;
        }
        return hide(spaced, to);
    }
    let whole = name.ends_with("authorization") || name.ends_with("cookie");
    let sure = whole || SECRET.iter().any(|s| name.ends_with(s));
    if !sure && !MAYBE.iter().any(|s| name.ends_with(s)) {
        return None;
    }
    // Optional closing quote of a JSON name, itself escaped in JSON within a string.
    let mut j = run(t, end, |c| c == '\\');
    let quoted = quote(at(t, j));
    j = if quoted { j + 1 } else { end };
    j = run(t, j, blank);
    let sign = at(t, j);
    if sign == '=' || (sign == ':' && at(t, j + 1) != ':') {
        // A file such as ".../portal-restore-token: No such file".
        if sign == ':' && slash(before(t, i)) {
            return None;
        }
        j = run(t, j + 1, |c| c == '=' || c == '>');
        j = run(t, j, blank);
    } else if sure && starts(t, spaced, "is ") {
        j = run(t, spaced + 2, blank);
    } else if sure && name.starts_with("--") && spaced > end && !starts(t, spaced, "or ") {
        j = spaced;
    } else if !(sure && spaced > end && quote(at(t, spaced))) {
        return None;
    }
    let open = run(t, j, |c| c == '\\');
    if quote(at(t, open)) {
        let from = open + 1;
        let mut to = from;
        while to < t.len() && t[to] != t[open] {
            if t[to] == '\\' {
                if open > j && at(t, to + 1) == t[open] {
                    break;
                }
                to += 1;
            }
            to += 1;
        }
        return hide(from, to.min(t.len()));
    }
    let to = if whole {
        t.len()
    } else if quoted {
        run(t, j, |c| {
            !c.is_whitespace() && !matches!(c, ',' | '}' | ']')
        })
    } else {
        value(t, j)
    };
    let plain = text(&t[j..to]);
    let flag = matches!(plain.as_str(), "true" | "false" | "null");
    let number = plain.len() <= 4 && plain.chars().all(|c| c.is_ascii_digit());
    if (quoted && flag) || (!sure && (sign == ':' || flag || number)) {
        return None;
    }
    hide(j, to)
}

fn address(t: &Text, i: usize) -> Option<(usize, String)> {
    // Don't rescan a whole run of punctuation at each dot.
    if t[i] == '.' || alnum(before(t, i)) {
        return None;
    }
    mac(t, i).or_else(|| ipv6(t, i)).or_else(|| ipv4(t, i))
}

fn mac(t: &Text, i: usize) -> Option<(usize, String)> {
    let hex = |c: char| c.is_ascii_hexdigit();
    let found = |end| Some((end, "<mac>".to_string()));
    // Linux names USB network cards after their address.
    if starts(t, i, "enx") || starts(t, i, "wlx") {
        let end = run(t, i + 3, hex);
        return if end - i == 15 && !alnum(at(t, end)) {
            Some((end, text(&t[i..i + 3]) + "<mac>"))
        } else {
            None
        };
    }
    // Bluetooth sound devices write theirs with underscores.
    let sep = at(t, i + 2);
    if matches!(sep, ':' | '-' | '_') {
        let (mut j, mut pairs) = (i, 0);
        while hex(at(t, j)) && hex(at(t, j + 1)) && !alnum(at(t, j + 2)) {
            pairs += 1;
            j += 2;
            if at(t, j) != sep {
                break;
            }
            j += 1;
        }
        // Longer ones: InfiniBand, and the fingerprints of keys.
        if pairs == 6 || pairs >= 8 {
            return found(if t[j - 1] == sep { j - 1 } else { j });
        }
    }
    // aabb.ccdd.eeff
    let end = run(t, i, |c| hex(c) || c == '.');
    let groups = text(&t[i..end]);
    let groups: Vec<&str> = groups.trim_end_matches('.').split('.').collect();
    let letter = t[i..end].iter().any(|c| c.is_ascii_alphabetic());
    if groups.len() == 3 && groups.iter().all(|g| g.len() == 4) && letter && !alnum(at(t, end)) {
        return found(i + 14);
    }
    None
}

fn ipv6(t: &Text, i: usize) -> Option<(usize, String)> {
    let prev = before(t, i);
    if prev == '_' || (prev == ':' && i > 1 && t[i - 2] == ':') {
        return None;
    }
    if t[i] == ':' && at(t, i + 1) != ':' {
        return None;
    }
    let mut end = run(t, i, |c| c.is_ascii_hexdigit() || c == ':' || c == '.');
    // `voxl::cafe::begin` isn't one.
    if alnum(at(t, end)) || at(t, end) == '_' {
        return None;
    }
    while end > i && (t[end - 1] == '.' || (t[end - 1] == ':' && before(t, end - 1) != ':')) {
        end -= 1;
    }
    let s = lower(&t[i..end]);
    if s == "::" {
        return (prev == '[' && at(t, end) == ']').then(|| (end, "<any-ip>".into()));
    }
    let (head, tail) = match s.split_once("::") {
        Some((a, b)) => (a, Some(b)),
        None => (s.as_str(), None),
    };
    let mut groups: Vec<&str> = head.split(':').filter(|_| !head.is_empty()).collect();
    if let Some(b) = tail.filter(|b| !b.is_empty()) {
        groups.extend(b.split(':'));
    }
    let v4 = groups.last().and_then(|g| quad(g));
    if v4.is_some() {
        groups.pop();
    }
    let n = groups.len() + if v4.is_some() { 2 } else { 0 };
    if groups
        .iter()
        .any(|g| g.is_empty() || g.len() > 4 || g.contains('.'))
    {
        return None;
    }
    let digit = s.chars().any(|c| c.is_ascii_digit());
    if !(tail.is_some() && n < 8 && (digit || n > 2) || tail.is_none() && n == 8) {
        return None;
    }
    let kind = if let Some(q) = v4 {
        kind(q)
    } else if s == "::1" {
        "<loopback-ip>"
    } else if head.len() >= 4
        && ["fc", "fd", "fe8", "fe9", "fea", "feb"]
            .iter()
            .any(|p| head.starts_with(p))
    {
        "<private-ip>"
    } else {
        "<public-ip>"
    };
    if at(t, end) == '%' {
        end = run(t, end + 1, |c| alnum(c) || matches!(c, '-' | '_' | '.'));
        end = unpunctuated(t, i, end);
    }
    Some((end, kind.into()))
}

fn quad(s: &str) -> Option<[u32; 4]> {
    let parts: Vec<&str> = s.split('.').collect();
    let mut q = [0; 4];
    if parts.len() != 4 {
        return None;
    }
    for (n, p) in parts.iter().enumerate() {
        if p.is_empty() || p.len() > 3 || !p.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        q[n] = p.parse().ok().filter(|&v| v < 256)?;
    }
    Some(q)
}

fn ipv4(t: &Text, i: usize) -> Option<(usize, String)> {
    if before(t, i) == '.' && i > 1 && alnum(t[i - 2]) {
        return None;
    }
    let mut end = run(t, i, |c| c.is_ascii_digit() || c == '.');
    while end > i && t[end - 1] == '.' {
        end -= 1;
    }
    let q = quad(&text(&t[i..end]))?;
    // "Chrome/143.0.0.0": the version browsers give themselves.
    if q[0] != 0 && q[1..] == [0, 0, 0] {
        return None;
    }
    Some((end, kind(q).into()))
}

/// Says what sort of address it was: that is often what matters, and points at nobody.
fn kind(q: [u32; 4]) -> &'static str {
    match q {
        [0, 0, 0, 0] => "<any-ip>",
        [127, ..] => "<loopback-ip>",
        [10, ..] | [192, 168, ..] | [169, 254, ..] => "<private-ip>",
        [172, b, ..] if b >> 4 == 1 => "<private-ip>",
        [100, b, ..] if b >> 6 == 1 => "<private-ip>",
        _ => "<public-ip>",
    }
}

fn named(t: &Text, i: usize, name: &[String]) -> Option<(usize, String)> {
    let end = i + name.len();
    let whole = !alnum(before(t, i)) && !alnum(at(t, end));
    // A Mac called "mac" must not take `voxl::mac::screen` with it.
    let module = starts(t, end, "::") || (i > 1 && t[i - 1] == ':' && t[i - 2] == ':');
    let same = end <= t.len() && name.iter().zip(&t[i..]).all(|(n, &c)| *n == fold(c));
    (whole && !module && same).then(|| (end, "<name>".into()))
}

/// `/home/someone/...`, `/Users/someone/...`, `C:\Users\someone\...` and `~/...`.
fn home(t: &Text, i: usize) -> Option<(usize, String)> {
    let prev = before(t, i);
    let part = |c: char| {
        !c.is_whitespace() && !slash(c) && !quote(c) && !matches!(c, ':' | ';' | ',' | ')')
    };
    let mut out = String::from("~");
    let mut end = i + 1;
    if t[i] != '~' || alnum(prev) || slash(prev) {
        let drive = t[i].is_ascii_alphabetic() && at(t, i + 1) == ':' && !alnum(prev);
        if !drive && (!slash(t[i]) || slash(prev)) {
            return None;
        }
        let root = if drive { i + 2 } else { i };
        let folder = run(t, root, slash);
        let after = run(t, folder, |c| c.is_ascii_alphabetic());
        let user = run(t, after, slash);
        if folder == root || user == after {
            return None;
        }
        let name = text(&t[folder..after]);
        if name != "home" && !name.eq_ignore_ascii_case("users") {
            return None;
        }
        end = run(t, user, part);
        if at(t, after) == '\\' {
            // Windows allows spaces in it.
            let far = run(t, user, |c| {
                !slash(c) && !matches!(c, ':' | '"' | '|' | '?' | '*')
            });
            if at(t, far) == '\\' {
                end = far;
            }
        }
        if end == user || matches!(lower(&t[user..end]).as_str(), "shared" | "public") {
            return None;
        }
        if alnum(prev) || prev == '>' {
            out = text(&t[i..user]) + "<name>";
        }
    }
    // Hidden and well-known folders help; the user's own don't concern anyone.
    let first = run(t, end, slash);
    let next = run(t, first, part);
    if first == end || next == first {
        return Some((end, out));
    }
    let top = text(&t[first..next]);
    out.push_str(&text(&t[end..first]));
    let mut from = first;
    end = next;
    if top.starts_with('.') || ["Library", "AppData", "<path>"].contains(&top.as_str()) {
        return Some((end, out + &top));
    }
    if FOLDERS.contains(&top.as_str()) {
        out.push_str(&top);
        let more = run(t, end, slash);
        if more == end || more == t.len() || t[more].is_whitespace() {
            return Some((end, out));
        }
        out.push_str(&text(&t[end..more]));
        from = more;
    }
    end = if quote(prev) {
        run(t, from, |c| c != prev)
    } else {
        value(t, from)
    };
    Some((end, out + "<path>"))
}

/// Long random text: tokens and keys nobody labelled, UUIDs, serial numbers.
fn opaque(t: &Text, i: usize) -> Option<(usize, String)> {
    if !word(t[i]) || word(before(t, i)) {
        return None;
    }
    let end = run(t, i, word);
    let s = &t[i..end];
    if s.len() < 20 || !s.iter().any(|c| c.is_ascii_digit()) {
        return None;
    }
    let class = |c: char| match c {
        'a'..='z' => 1,
        'A'..='Z' => 2,
        '0'..='9' => 3,
        _ => 0,
    };
    // Random text keeps changing between small letters, capitals and digits; names don't.
    let changes = s
        .windows(2)
        .filter(|w| class(w[0]) != class(w[1]) && class(w[0]) * class(w[1]) > 0)
        .count();
    let hex = s.iter().filter(|c| c.is_ascii_hexdigit()).count();
    let dashes = s.iter().filter(|&&c| c == '-').count();
    let letter = s.iter().any(|c| c.is_ascii_alphabetic());
    let coded = letter && hex >= 20 && hex + dashes == s.len();
    (coded || changes * 5 >= s.len() * 2).then(|| (end, "<secret>".into()))
}

/// `someone@machine`, which covers e-mail addresses.
fn account(t: &Text, i: usize) -> Option<(usize, String)> {
    let part = |c: char| alnum(c) || matches!(c, '.' | '_' | '+' | '-');
    if !(t[i].is_alphabetic() || t[i] == '<') || part(before(t, i)) {
        return None;
    }
    // What `url` left of `https://user:password@host`.
    if starts(t, i, "<secret>") {
        return None;
    }
    let side = |i: usize| match at(t, i) {
        '<' => run(t, i, |c| c != '>' && !c.is_whitespace()) + 1,
        c if c.is_alphabetic() => run(t, i, part),
        _ => i,
    };
    let sign = side(i);
    if at(t, sign) != '@' {
        return None;
    }
    let end = side(sign + 1).min(t.len());
    let end = unpunctuated(t, sign + 1, end);
    (end > sign + 1).then(|| (end, "<name>@<host>".into()))
}

/// A host name without a scheme, known by its last part.
fn host(t: &Text, i: usize) -> Option<(usize, String)> {
    let part = |c: char| alnum(c) || c == '.' || c == '-';
    let prev = before(t, i);
    if !alnum(t[i]) || part(prev) || slash(prev) || prev == '_' {
        return None;
    }
    let run_end = run(t, i, part);
    let end = unpunctuated(t, i, run_end);
    let s = lower(&t[i..end]);
    let last = s.rsplit_once('.')?.1;
    // `com.apple.screencapture` and `libx264.so` end otherwise.
    let known = DOMAINS.contains(&last) && !s.contains("..") && at(t, run_end) != '_';
    known.then(|| (end, "<host>".into()))
}

/// "Connor's AirPods": devices are often named after their owner.
fn owner(t: &Text, i: usize) -> Option<(usize, String)> {
    if !t[i].is_uppercase() || alnum(before(t, i)) {
        return None;
    }
    let mut j = i;
    loop {
        let end = run(t, j, char::is_alphabetic);
        let apostrophe = matches!(at(t, end), '\'' | '\u{2019}');
        if apostrophe && starts(t, end + 1, "s ") {
            let name = text(&t[j..end]);
            let brand = name.chars().all(char::is_uppercase) || NOT_PEOPLE.contains(&&*name);
            let thing = at(t, end + 3).is_uppercase();
            return (thing && !brand).then(|| (end, "<name>".into()));
        }
        if at(t, end) != ' ' || !at(t, end + 1).is_uppercase() {
            return None;
        }
        j = end + 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(serde::Deserialize)]
    struct Case {
        r#in: String,
        out: String,
        #[serde(default)]
        names: Vec<String>,
    }

    fn cases() -> Vec<Case> {
        // Also run in the standalone client tree, without the server's fixtures.
        let shared = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../tests/fixtures/redact.json");
        let data = match std::fs::read_to_string(shared) {
            Ok(data) => data,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => r##"[
 {
  "in": "[2026-12-24T16:06:33Z INFO  voxl::server] listening on http://0.0.0.0:6901",
  "out": "[2026-12-24T16:06:33Z INFO  voxl::server] listening on http://<any-ip>:6901"
 },
 {
  "in": "login on: sign in at https://desk.example.org:6901/ with the password, or open https://desk.example.org:6901/?token=<password>",
  "out": "login on: sign in at https://<host>:6901/ with the password, or open https://<host>:6901/?<query>"
 },
 {
  "in": "uploaded /home/connor/Desktop/My tax (2025).pdf (120034 bytes)",
  "out": "uploaded <path> (120034 bytes)"
 },
 {
  "in": "portal: starting the session (with the restore token from the last run)",
  "out": "portal: starting the session (with the restore token from the last run)"
 },
 {
  "in": "microphone: playing into \"Connor’s AirPods Pro\"; apps record from its input",
  "out": "microphone: playing into \"<name>’s AirPods Pro\"; apps record from its input"
 },
 {
  "in": "camera: writing to /dev/video10 (\"Voxl\", v4l2loopback), YUYV 1280x720 at 30 fps; apps on the desktop can pick it",
  "out": "camera: writing to /dev/video10 (\"Voxl\", v4l2loopback), YUYV 1280x720 at 30 fps; apps on the desktop can pick it"
 },
 {
  "in": "capturing 2560x1440 @ 120 fps, preset ultrafast threads 4",
  "out": "capturing 2560x1440 @ 120 fps, preset ultrafast threads 4"
 },
 {
  "in": "VideoToolbox unavailable (OSStatus -12903); encoding with x264",
  "out": "VideoToolbox unavailable (OSStatus -12903); encoding with x264"
 },
 {
  "in": "configure failed NotSupportedError: avc1.640034 at 3840x2160",
  "out": "configure failed NotSupportedError: avc1.640034 at 3840x2160"
 },
 {
  "in": "libvoxl 0.4.1, viewer 9f3c1a2b4d5e6f70, 12.5 MiB, 97.5%, 50.03 Mbps, macOS 26.5",
  "out": "libvoxl 0.4.1, viewer 9f3c1a2b4d5e6f70, 12.5 MiB, 97.5%, 50.03 Mbps, macOS 26.5"
 },
 {
  "in": "{\"t\":\"voice\",\"key\":\"hunter2\",\"session\":\"x9\"}",
  "out": "{\"t\":\"voice\",\"key\":\"<secret>\",\"session\":\"<secret>\"}"
 },
 {
  "in": "proxy http://bob:hunter2@proxy.corp:3128/ refused",
  "out": "proxy http://<secret>@<host>:3128/ refused"
 },
 {
  "in": "[2001:db8::5]:443 and 2001:db8:1:2:3:4:5:6, ::ffff:192.168.1.5",
  "out": "[<public-ip>]:443 and <public-ip>, <private-ip>"
 },
 {
  "in": "com.apple.screencapture, libx264.so, client.js, org.freedesktop.portal.Desktop, playwright@1.66.0",
  "out": "com.apple.screencapture, libx264.so, client.js, org.freedesktop.portal.Desktop, playwright@1.66.0"
 },
 {
  "in": "path \"C:\\\\Users\\\\bob\\\\Documents\\\\cv.docx\"",
  "out": "path \"~\\\\Documents\\\\<path>\""
 }
]"##.to_string(),
            Err(e) => panic!("{e}"),
        };
        serde_json::from_str(&data).unwrap()
    }

    #[test]
    fn short_and_lowercase_authorization_values_are_still_credentials() {
        for s in [
            "Bearer abcdefgh",
            "Bearer Ab123",
            "Basic YTpi",
            "Basic djpv",
        ] {
            let cleaned = redact(s, &[]);
            assert!(cleaned.ends_with(" <secret>"));
            assert_eq!(redact(&cleaned, &[]), cleaned);
        }
        assert_eq!(
            redact("basic authentication is on", &[]),
            "basic authentication is on"
        );
    }

    #[test]
    fn redacts_the_cases_shared_with_the_viewer() {
        for c in cases() {
            assert_eq!(redact(&c.r#in, &c.names), c.out, "{}", c.r#in);
        }
    }

    #[test]
    fn redacting_again_changes_nothing() {
        for c in cases() {
            assert_eq!(redact(&c.out, &c.names), c.out);
        }
    }

    /// Cut anywhere, a line may be odd but must not panic.
    #[test]
    fn survives_any_cut() {
        for c in cases() {
            let t: Vec<char> = c.r#in.chars().collect();
            for i in 0..=t.len() {
                redact(&text(&t[i..]), &c.names);
                redact(&text(&t[..i]), &c.names);
            }
        }
    }
}
