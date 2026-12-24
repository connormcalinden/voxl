// Forward error correction for QUIC datagrams: puts back lost data shards from parity.
// Reed-Solomon over GF(256), polynomial 0x11d, with the Cauchy matrix of src/quic/fec.rs:
// parity i holds the sum over j of data[j] / ((data count + i) xor j).

const EXP = new Uint8Array(510);
const LOG = new Uint8Array(256);
for (let i = 0, x = 1; i < 255; i++) {
	EXP[i] = EXP[i + 255] = x;
	LOG[x] = i;
	x <<= 1;
	if (x & 0x100) x ^= 0x11d;
}

export const mul = (a: number, b: number) =>
	a && b ? EXP[LOG[a] + LOG[b]] : 0;
/** 1 / a. */
export const inv = (a: number) => EXP[255 - LOG[a]];

/** The multiples of each number: a lookup per byte is the fastest JavaScript has. */
const TIMES = Array.from({ length: 256 }, (_, a) =>
	Uint8Array.from({ length: 256 }, (__, b) => mul(a, b))
);

/** Most data shards, and most parity shards, in a group. */
export const MAX_SHARDS = 32;

// One decode at a time, so its working space can be shared.
const lost = new Uint8Array(MAX_SHARDS);
/** The equations for the lost shards, beside the identity that becomes their inverse. */
const m = new Uint8Array(MAX_SHARDS * MAX_SHARDS * 2);
let sums = new Uint8Array(0);

/** Turns the left half of `m` into the identity, and so the right one into its inverse. */
function invert(n: number) {
	const w = n * 2;
	for (let c = 0; c < n; c++) {
		// Every square part of a Cauchy matrix can be inverted, but not without swaps.
		let p = c;
		while (p < n && !m[p * w + c]) p++;
		if (p === n) return false;
		if (p !== c)
			for (let k = 0; k < w; k++) {
				const t = m[p * w + k];
				m[p * w + k] = m[c * w + k];
				m[c * w + k] = t;
			}
		const scale = TIMES[inv(m[c * w + c])];
		for (let k = 0; k < w; k++) m[c * w + k] = scale[m[c * w + k]];
		for (let r = 0; r < n; r++) {
			const f = m[r * w + c];
			if (r === c || !f) continue;
			const t = TIMES[f];
			for (let k = 0; k < w; k++) m[r * w + k] ^= t[m[c * w + k]];
		}
	}
	return true;
}

/**
 * Fills in the missing data shards of one group in `out`, where data shard j is at
 * `at + j * size` and those with bit j set in `have` are already in place. `parity` holds
 * the datagrams of parity shards `rows`, each with its shard after `head` bytes. Returns
 * how many shards it put back, or -1 if there isn't enough parity.
 */
export function recover(
	have: number,
	data: number,
	parity: readonly Uint8Array[],
	rows: ArrayLike<number>,
	head: number,
	size: number,
	out: Uint8Array,
	at: number
): number {
	let n = 0;
	for (let j = 0; j < data; j++) if (!((have >>> j) & 1)) lost[n++] = j;
	if (!n) return 0;
	if (parity.length < n) return -1;
	if (sums.length < n * size) sums = new Uint8Array(n * size);

	// Take what's known out of each parity shard: the lost shards' share is left.
	for (let r = 0; r < n; r++) {
		const x = data + rows[r];
		const base = r * size;
		const p = parity[r];
		for (let k = 0; k < size; k++) sums[base + k] = p[head + k];
		let few = 0;
		for (let j = 0; j < data; j++) {
			if (!((have >>> j) & 1)) continue;
			four[few++] = j;
			if (few < 4) continue;
			few = 0;
			add4(x, out, at, size, base);
		}
		while (few) add(x, four[--few], out, at, size, base);
		for (let c = 0; c < n; c++) {
			m[r * n * 2 + c] = inv(x ^ lost[c]);
			m[r * n * 2 + n + c] = r === c ? 1 : 0;
		}
	}
	if (!invert(n)) return -1;
	for (let l = 0; l < n; l++) {
		const to = at + lost[l] * size;
		for (let r = 0; r < n; r++) {
			const t = TIMES[m[l * n * 2 + n + r]];
			const base = r * size;
			if (!r) for (let k = 0; k < size; k++) out[to + k] = t[sums[base + k]];
			else for (let k = 0; k < size; k++) out[to + k] ^= t[sums[base + k]];
		}
	}
	return n;
}

const four = new Uint8Array(4);

/** Four shards in a pass: it reads and writes the sum a quarter as often. */
function add4(
	x: number,
	out: Uint8Array,
	at: number,
	size: number,
	base: number
) {
	const [a, b, c, d] = four;
	const ta = TIMES[inv(x ^ a)];
	const tb = TIMES[inv(x ^ b)];
	const tc = TIMES[inv(x ^ c)];
	const td = TIMES[inv(x ^ d)];
	const oa = at + a * size;
	const ob = at + b * size;
	const oc = at + c * size;
	const od = at + d * size;
	for (let k = 0; k < size; k++)
		sums[base + k] ^=
			ta[out[oa + k]] ^ tb[out[ob + k]] ^ tc[out[oc + k]] ^ td[out[od + k]];
}

function add(
	x: number,
	j: number,
	out: Uint8Array,
	at: number,
	size: number,
	base: number
) {
	const t = TIMES[inv(x ^ j)];
	const from = at + j * size;
	for (let k = 0; k < size; k++) sums[base + k] ^= t[out[from + k]];
}
