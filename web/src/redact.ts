// Takes private details out of text meant for pasting elsewhere ("Copy for AI"):
// passwords, tokens, addresses, host and user names, home folders. What helps with a
// problem stays: versions, sizes, times, ports.
//
// src/redact.rs does the same for the host's log lines, rule by rule, and both must pass
// tests/fixtures/redact.json. When in doubt a rule takes too much rather than too little.

/** One element per character, so that positions mean the same as in Rust. */
type Text = string[];
/** Looks at one position: where the match ends and what goes in its place. */
type Rule = (t: Text, i: number) => [end: number, by: string] | null;

/** Words whose value is always private, whatever it looks like. */
const SECRET = [
	'password',
	'passwd',
	'passphrase',
	'pwd',
	'token',
	'secret',
	'credential',
	'credentials',
	'apikey',
	'api_key',
	'api-key',
];
/** Words that also have harmless meanings: only `word=value` and `"word":"value"` count. */
const MAYBE = ['key', 'session', 'sid', 'ticket', 'auth', 'nonce', 'signature'];
/** Last parts of a host name written without a scheme. */
const DOMAINS = new Set(
	(
		'local lan home internal intranet corp localdomain arpa box ' +
		'com net org io dev me eu de uk fr nl ca au cloud xyz info'
	).split(' ')
);
/** Folders everyone has, so they say nothing about this user. */
const FOLDERS = new Set([
	'Desktop',
	'Documents',
	'Downloads',
	'Movies',
	'Music',
	'Pictures',
	'Public',
	'Videos',
	'Library',
	'AppData',
]);
/** Capitalised words before an 's that aren't somebody's name. */
const NOT_PEOPLE = new Set([
	'Apple',
	'Chrome',
	'Firefox',
	'It',
	'Let',
	'Linux',
	'Mac',
	'PipeWire',
	'PulseAudio',
	'That',
	'Windows',
]);

/**
 * `s` without passwords, tokens, addresses, host and user names or home folders. `names`
 * are host and user names known here, taken out wherever they stand as a word of their own.
 */
export function redact(s: string, names: readonly string[] = []): string {
	return s
		.split('\n')
		.map((line) => one(line, names))
		.join('\n');
}

function one(line: string, names: readonly string[]): string {
	let t: Text = Array.from(files(line));
	for (const rule of [url, secret, address]) t = replace(t, rule);
	const known = names
		.map((n) => n.trim())
		// Taking these out would hide more than it protects.
		.filter(
			(n) =>
				Array.from(n).length > 1 &&
				!/^\d+$/.test(n) &&
				!['voxl', 'root', 'localhost'].includes(n.toLowerCase())
		)
		.map((n) => Array.from(n, (c) => c.toLowerCase()));
	// "connor-pc" before "connor".
	known.sort((a, b) => b.length - a.length);
	for (const name of known) t = replace(t, (u, i) => named(u, i, name));
	for (const rule of [home, opaque, account, host, owner]) t = replace(t, rule);
	return t.join('');
}

function replace(t: Text, rule: Rule): Text {
	const out: Text = [];
	for (let i = 0; i < t.length;) {
		const found = rule(t, i);
		if (found) {
			out.push(...found[1]);
			i = found[0];
		} else out.push(t[i++]);
	}
	return out;
}

const at = (t: Text, i: number) => t[i] ?? '\0';
const text = (t: Text, from: number, to: number) => t.slice(from, to).join('');
const lower = (t: Text, from: number, to: number) =>
	text(t, from, to).replace(/[A-Z]/g, (c) => c.toLowerCase());
/** The end of the run from `i` of characters that satisfy `f`. */
function run(t: Text, i: number, f: (c: string) => boolean) {
	while (i < t.length && f(t[i])) i++;
	return i;
}
const alnum = (c: string) => /[\p{Alphabetic}\p{N}]/u.test(c);
const alphabetic = (c: string) => /\p{Alphabetic}/u.test(c);
const uppercase = (c: string) => /\p{Uppercase}/u.test(c);
const digit = (c: string) => /[0-9]/.test(c);
const hexDigit = (c: string) => /[0-9a-f]/i.test(c);
const word = (c: string) => /[A-Za-z0-9_-]/.test(c);
const blank = (c: string) => c === ' ' || c === '\t';
const space = (c: string) => /\p{White_Space}/u.test(c);
const slash = (c: string) => c === '/' || c === '\\';
const quote = (c: string) => c === '"' || c === "'" || c === '`';
const starts = (t: Text, i: number, s: string) =>
	Array.from(s).every((c, n) => at(t, i + n) === c);
/** Steps back over punctuation that belongs to the sentence, not to the value. */
function unpunctuated(t: Text, start: number, end: number) {
	while (end > start && ';,.:)]}'.includes(t[end - 1])) end--;
	return end;
}
/** The end of an unquoted value: values may hold any punctuation, so only a space ends one. */
function value(t: Text, start: number) {
	const end = run(t, start, (c) => !space(c));
	let trimmed = end;
	while (
		trimmed > start &&
		(quote(t[trimmed - 1]) || unpunctuated(t, start, trimmed) < trimmed)
	)
		trimmed--;
	return trimmed > start ? trimmed : end;
}

/** The names of files people send are theirs; they may hold spaces, so the message says
 *  where they end. */
function files(line: string) {
	for (const [start, end] of [
		['uploaded ', ' ('],
		['zipping ', ': '],
	]) {
		const i = line.indexOf(start) + start.length;
		const n = line.lastIndexOf(end);
		if (i < start.length || n < i || !/[/\\]/.test(line.slice(i, n))) continue;
		return line.slice(0, i) + '<path>' + line.slice(n);
	}
	return line;
}

/** `://user:password@host:port/path?query#hash`: the port and path stay. */
function url(t: Text, i: number): ReturnType<Rule> {
	if (!starts(t, i, '://') || !alnum(at(t, i - 1))) return null;
	const start = i + 3;
	let j = run(t, start, (c) => !space(c) && !'/?#\\"'.includes(c));
	let out = '://';
	let from = start;
	const sign = t.slice(start, j).lastIndexOf('@');
	if (sign >= 0) {
		out += '<secret>@';
		from += sign + 1;
	}
	if (at(t, from) === '[' || at(t, from) === '<') out += text(t, from, j);
	else if (bareIpv6(t.slice(from, j))) {
		const port = from + t.slice(from, j).lastIndexOf(':');
		out += '[' + text(t, from, port) + ']' + text(t, port, j);
	} else {
		const end = run(t, from, (c) => alnum(c) || '.-_%'.includes(c));
		const name = lower(t, from, end);
		// Addresses are left for the rule that says what kind they are.
		out += name === 'localhost' || /^[0-9.]*$/.test(name) ? name : '<host>';
		j = end;
	}
	const path = run(
		t,
		j,
		(c) => !space(c) && !quote(c) && c !== '?' && c !== '#'
	);
	out += text(t, j, path);
	j = path;
	if (
		(at(t, j) === '?' || at(t, j) === '#') &&
		j + 1 < t.length &&
		!space(t[j + 1])
	) {
		out += t[j] + '<query>';
		j = run(t, j + 1, (c) => !space(c) && c !== '"');
		j = Math.max(unpunctuated(t, path + 1, j), path + 1);
	}
	return [j, out];
}

/** "listening on http://fd12::7:6901" lacks the brackets. */
const bareIpv6 = (t: Text) =>
	/^[0-9a-f:.]+(%.*)?$/i.test(t.join('')) &&
	t.filter((c) => c === ':').length > 2;

/** The value after a word such as `password`, `?token=` or `Authorization:`. */
function secret(t: Text, i: number): ReturnType<Rule> {
	if (!word(t[i]) || word(at(t, i - 1))) return null;
	const end = run(t, i, word);
	const name = lower(t, i, end);
	const hide = (from: number, to: number): ReturnType<Rule> =>
		to > from ? [to, text(t, i, from) + '<secret>'] : null;
	const spaced = run(t, end, blank);
	if (spaced > end && (name === 'bearer' || name === 'basic')) {
		const to = value(t, spaced);
		// Not "basic login".
		const coded = /[^a-z]/.test(text(t, spaced, to));
		return to - spaced >= 8 && coded ? hide(spaced, to) : null;
	}
	const ends = (s: string) => name.endsWith(s);
	const whole = ends('authorization') || ends('cookie');
	const sure = whole || SECRET.some(ends);
	if (!sure && !MAYBE.some(ends)) return null;
	// Optional closing quote of a JSON name, itself escaped in JSON within a string.
	let j = run(t, end, (c) => c === '\\');
	const quoted = quote(at(t, j));
	j = quoted ? j + 1 : end;
	j = run(t, j, blank);
	const sign = at(t, j);
	if (sign === '=' || (sign === ':' && at(t, j + 1) !== ':')) {
		// A file such as ".../portal-restore-token: No such file".
		if (sign === ':' && slash(at(t, i - 1))) return null;
		j = run(t, j + 1, (c) => c === '=' || c === '>');
		j = run(t, j, blank);
	} else if (sure && starts(t, spaced, 'is ')) j = run(t, spaced + 2, blank);
	else if (
		sure &&
		name.startsWith('--') &&
		spaced > end &&
		!starts(t, spaced, 'or ')
	)
		j = spaced;
	else if (!(sure && spaced > end && quote(at(t, spaced)))) return null;
	const open = run(t, j, (c) => c === '\\');
	if (quote(at(t, open))) {
		let to = open + 1;
		while (to < t.length && t[to] !== t[open]) {
			if (t[to] === '\\') {
				if (open > j && at(t, to + 1) === t[open]) break;
				to++;
			}
			to++;
		}
		return hide(open + 1, Math.min(to, t.length));
	}
	const to = whole
		? t.length
		: quoted
			? run(t, j, (c) => !space(c) && !',}]'.includes(c))
			: value(t, j);
	const plain = text(t, j, to);
	const flag = /^(true|false|null)$/.test(plain);
	if (
		(quoted && flag) ||
		(!sure && (sign === ':' || flag || /^[0-9]{0,4}$/.test(plain)))
	)
		return null;
	return hide(j, to);
}

function address(t: Text, i: number): ReturnType<Rule> {
	if (alnum(at(t, i - 1))) return null;
	return mac(t, i) ?? ipv6(t, i) ?? ipv4(t, i);
}

function mac(t: Text, i: number): ReturnType<Rule> {
	// Linux names USB network cards after their address.
	if (starts(t, i, 'enx') || starts(t, i, 'wlx')) {
		const end = run(t, i + 3, hexDigit);
		return end - i === 15 && !alnum(at(t, end))
			? [end, text(t, i, i + 3) + '<mac>']
			: null;
	}
	// Bluetooth sound devices write theirs with underscores.
	const sep = at(t, i + 2);
	if (sep === ':' || sep === '-' || sep === '_') {
		let j = i;
		let pairs = 0;
		while (
			hexDigit(at(t, j)) &&
			hexDigit(at(t, j + 1)) &&
			!alnum(at(t, j + 2))
		) {
			pairs++;
			j += 2;
			if (at(t, j) !== sep) break;
			j++;
		}
		// Longer ones: InfiniBand, and the fingerprints of keys.
		if (pairs === 6 || pairs >= 8)
			return [t[j - 1] === sep ? j - 1 : j, '<mac>'];
	}
	// aabb.ccdd.eeff
	const end = run(t, i, (c) => hexDigit(c) || c === '.');
	const s = text(t, i, end).replace(/\.+$/, '');
	return /^[0-9a-f]{4}(\.[0-9a-f]{4}){2}$/i.test(s) &&
		/[a-f]/i.test(s) &&
		!alnum(at(t, end))
		? [i + 14, '<mac>']
		: null;
}

function ipv6(t: Text, i: number): ReturnType<Rule> {
	const prev = at(t, i - 1);
	if (prev === '_' || (prev === ':' && at(t, i - 2) === ':')) return null;
	if (t[i] === ':' && at(t, i + 1) !== ':') return null;
	let end = run(t, i, (c) => hexDigit(c) || c === ':' || c === '.');
	// `voxl::cafe::begin` isn't one.
	if (alnum(at(t, end)) || at(t, end) === '_') return null;
	while (
		end > i &&
		(t[end - 1] === '.' || (t[end - 1] === ':' && at(t, end - 2) !== ':'))
	)
		end--;
	const s = lower(t, i, end);
	if (s === '::')
		return prev === '[' && at(t, end) === ']' ? [end, '<any-ip>'] : null;
	const short = s.indexOf('::');
	const head = short < 0 ? s : s.slice(0, short);
	const tail = short < 0 ? '' : s.slice(short + 2);
	const groups = head ? head.split(':') : [];
	if (tail) groups.push(...tail.split(':'));
	const v4 = quad(groups.at(-1) ?? '');
	if (v4) groups.pop();
	const n = groups.length + (v4 ? 2 : 0);
	if (!groups.every((g) => /^[0-9a-f]{1,4}$/.test(g))) return null;
	if (short < 0 ? n !== 8 : n >= 8 || !(/[0-9]/.test(s) || n > 2)) return null;
	const by = v4
		? kind(v4)
		: s === '::1'
			? '<loopback-ip>'
			: /^(f[cd]..|fe[89ab].)/.test(head)
				? '<private-ip>'
				: '<public-ip>';
	if (at(t, end) === '%') {
		end = run(t, end + 1, (c) => alnum(c) || '-_.'.includes(c));
		end = unpunctuated(t, i, end);
	}
	return [end, by];
}

function quad(s: string): number[] | null {
	if (!/^[0-9]{1,3}(\.[0-9]{1,3}){3}$/.test(s)) return null;
	const q = s.split('.').map(Number);
	return q.every((v) => v < 256) ? q : null;
}

function ipv4(t: Text, i: number): ReturnType<Rule> {
	if (at(t, i - 1) === '.' && alnum(at(t, i - 2))) return null;
	let end = run(t, i, (c) => digit(c) || c === '.');
	while (end > i && t[end - 1] === '.') end--;
	const q = quad(text(t, i, end));
	// "Chrome/143.0.0.0": the version browsers give themselves.
	if (!q || (q[0] && !q[1] && !q[2] && !q[3])) return null;
	return [end, kind(q)];
}

/** Says what sort of address it was: that is often what matters, and points at nobody. */
function kind([a, b, c, d]: number[]) {
	if (!a && !b && !c && !d) return '<any-ip>';
	if (a === 127) return '<loopback-ip>';
	return a === 10 ||
		(a === 192 && b === 168) ||
		(a === 169 && b === 254) ||
		(a === 172 && b >> 4 === 1) ||
		(a === 100 && b >> 6 === 1)
		? '<private-ip>'
		: '<public-ip>';
}

function named(t: Text, i: number, name: Text): ReturnType<Rule> {
	const end = i + name.length;
	const whole = !alnum(at(t, i - 1)) && !alnum(at(t, end));
	// A Mac called "mac" must not take `voxl::mac::screen` with it.
	const module =
		starts(t, end, '::') || (at(t, i - 1) === ':' && at(t, i - 2) === ':');
	return whole &&
		!module &&
		name.every((c, n) => c === at(t, i + n).toLowerCase())
		? [end, '<name>']
		: null;
}

/** `/home/someone/...`, `/Users/someone/...`, `C:\Users\someone\...` and `~/...`. */
function home(t: Text, i: number): ReturnType<Rule> {
	const prev = at(t, i - 1);
	const part = (c: string) =>
		!space(c) && !slash(c) && !quote(c) && !':;,)'.includes(c);
	let out = '~';
	let end = i + 1;
	if (t[i] !== '~' || alnum(prev) || slash(prev)) {
		const drive = /[A-Za-z]/.test(t[i]) && at(t, i + 1) === ':' && !alnum(prev);
		const root = drive ? i + 2 : i;
		const folder = run(t, root, slash);
		const after = run(t, folder, (c) => /[A-Za-z]/.test(c));
		const user = run(t, after, slash);
		if (folder === root || user === after || (!drive && slash(prev)))
			return null;
		if (!/^(home|[Uu][Ss][Ee][Rr][Ss])$/.test(text(t, folder, after)))
			return null;
		end = run(t, user, part);
		if (at(t, after) === '\\') {
			// Windows allows spaces in it.
			const far = run(t, user, (c) => !slash(c) && !':"|?*'.includes(c));
			if (at(t, far) === '\\') end = far;
		}
		if (end === user || /^(shared|public)$/.test(lower(t, user, end)))
			return null;
		if (alnum(prev) || prev === '>') out = text(t, i, user) + '<name>';
	}
	// Hidden and well-known folders help; the user's own don't concern anyone.
	const first = run(t, end, slash);
	const next = run(t, first, part);
	if (first === end || next === first) return [end, out];
	const top = text(t, first, next);
	out += text(t, end, first);
	let from = first;
	end = next;
	if (
		top.startsWith('.') ||
		top === 'Library' ||
		top === 'AppData' ||
		top === '<path>'
	)
		return [end, out + top];
	if (FOLDERS.has(top)) {
		out += top;
		const more = run(t, end, slash);
		if (more === end || more === t.length || space(t[more])) return [end, out];
		out += text(t, end, more);
		from = more;
	}
	end = quote(prev) ? run(t, from, (c) => c !== prev) : value(t, from);
	return [end, out + '<path>'];
}

/** Long random text: tokens and keys nobody labelled, UUIDs, serial numbers. */
function opaque(t: Text, i: number): ReturnType<Rule> {
	if (!word(t[i]) || word(at(t, i - 1))) return null;
	const end = run(t, i, word);
	const s = text(t, i, end);
	if (s.length < 20 || !/[0-9]/.test(s)) return null;
	const kindOf = (c: string) =>
		/[a-z]/.test(c) ? 1 : /[A-Z]/.test(c) ? 2 : digit(c) ? 3 : 0;
	// Random text keeps changing between small letters, capitals and digits; names don't.
	let changes = 0;
	for (let n = 1; n < s.length; n++) {
		const [a, b] = [kindOf(s[n - 1]), kindOf(s[n])];
		if (a && b && a !== b) changes++;
	}
	const hex = s.replaceAll('-', '');
	const coded = /^[0-9a-f]{20,}$/i.test(hex) && /[a-f]/i.test(hex);
	return coded || changes * 5 >= s.length * 2 ? [end, '<secret>'] : null;
}

/** `someone@machine`, which covers e-mail addresses. */
function account(t: Text, i: number): ReturnType<Rule> {
	const part = (c: string) => alnum(c) || '._+-'.includes(c);
	if (!(alphabetic(t[i]) || t[i] === '<') || part(at(t, i - 1))) return null;
	// What `url` left of `https://user:password@host`.
	if (starts(t, i, '<secret>')) return null;
	const side = (from: number) =>
		at(t, from) === '<'
			? run(t, from, (c) => c !== '>' && !space(c)) + 1
			: alphabetic(at(t, from))
				? run(t, from, part)
				: from;
	const sign = side(i);
	if (at(t, sign) !== '@') return null;
	const end = unpunctuated(t, sign + 1, Math.min(side(sign + 1), t.length));
	return end > sign + 1 ? [end, '<name>@<host>'] : null;
}

/** A host name without a scheme, known by its last part. */
function host(t: Text, i: number): ReturnType<Rule> {
	const part = (c: string) => alnum(c) || c === '.' || c === '-';
	const prev = at(t, i - 1);
	if (!alnum(t[i]) || part(prev) || slash(prev) || prev === '_') return null;
	const far = run(t, i, part);
	const end = unpunctuated(t, i, far);
	const s = lower(t, i, end);
	const dot = s.lastIndexOf('.');
	// `com.apple.screencapture` and `libx264.so` end otherwise.
	return dot >= 0 &&
		DOMAINS.has(s.slice(dot + 1)) &&
		!s.includes('..') &&
		at(t, far) !== '_'
		? [end, '<host>']
		: null;
}

/** "Connor's AirPods": devices are often named after their owner. */
function owner(t: Text, i: number): ReturnType<Rule> {
	if (!uppercase(t[i]) || alnum(at(t, i - 1))) return null;
	for (let j = i; ;) {
		const end = run(t, j, alphabetic);
		const mark = at(t, end);
		if ((mark === "'" || mark === '\u2019') && starts(t, end + 1, 's ')) {
			const name = t.slice(j, end);
			const brand = name.every(uppercase) || NOT_PEOPLE.has(name.join(''));
			return uppercase(at(t, end + 3)) && !brand ? [end, '<name>'] : null;
		}
		if (mark !== ' ' || !uppercase(at(t, end + 1))) return null;
		j = end + 1;
	}
}
