// The viewer's end of the second connection (src/quic): WebTransport straight to the host
// over UDP, for video and desktop audio. The WebSocket stays, and takes over if this fails.

/** What the host offers over the WebSocket. */
export interface QuicOffer {
	port: number;
	/** SHA-256 of the certificates the host may show, base64. */
	hashes: string[];
	/** The host's own addresses. */
	addrs: string[];
	/** Good for one connection, within 30 s. */
	key: string;
}

/** Where to try, and for how long. */
export interface QuicDial extends QuicOffer {
	/** Host names or addresses, IPv6 with or without brackets. */
	hosts: string[];
	/** ms */
	limit?: number;
}

export interface QuicLink {
	/** Whether it connected. Never rejects. */
	opened: Promise<boolean>;
	/** The host may have taken the key, so it may believe this link is up. */
	claimed(): boolean;
	/** Quietly: `onClose` isn't called. */
	close(): void;
}

/** How long to look for an address that answers, ms. */
export const DIAL_LIMIT = 3000;
/** How long the host may take over the key before the next address gets its turn, ms. */
const REPLY_LIMIT = 1000;
/** Datagrams the browser may hold for us while this thread is busy: some 100 ms at 200 Mbps. */
const HELD = 2048;
/** No message is bigger than this. */
const MAX_STREAM = 32 * 1024 * 1024;

export const quicSupported = () =>
	typeof WebTransport === 'function' &&
	typeof ReadableStream === 'function' &&
	self.isSecureContext;

export function bytesOf(base64: string): Uint8Array<ArrayBuffer> {
	return Uint8Array.from(atob(base64), (c) => c.charCodeAt(0));
}

function dial(host: string, offer: QuicOffer): WebTransport {
	const name = host.includes(':') && host[0] !== '[' ? `[${host}]` : host;
	const wt = new WebTransport(`https://${name}:${offer.port}/qt`, {
		// The host's certificate is its own; these pins are what makes it trusted.
		serverCertificateHashes: offer.hashes.map((h) => ({
			algorithm: 'sha-256',
			value: bytesOf(h),
		})),
	});
	// Both reject when it fails, which is reported another way.
	wt.closed.catch(() => {});
	wt.ready.catch(() => {});
	return wt;
}

function hangUp(wt: WebTransport) {
	try {
		wt.close();
	} catch {}
}

/** Shows the key; resolves once the host has said ok. */
async function introduce(wt: WebTransport, key: string) {
	const stream = await wt.createBidirectionalStream();
	const writer = stream.writable.getWriter();
	const sent = writer.write(new TextEncoder().encode(key));
	// The reply decides, not whether our half closed neatly.
	sent.then(() => writer.close()).catch(() => {});
	const reader = stream.readable.getReader();
	let reply = '';
	while (reply.length < 2) {
		// oxlint-disable-next-line no-await-in-loop
		const { value, done } = await reader.read();
		if (done) break;
		reply += new TextDecoder().decode(value);
	}
	if (reply !== 'ok') throw new Error('refused');
}

/** All of a stream, or null if it is absurdly long. */
async function readAll(
	stream: ReadableStream<Uint8Array>
): Promise<Uint8Array | null> {
	const parts: Uint8Array[] = [];
	let size = 0;
	const reader = stream.getReader();
	for (;;) {
		// oxlint-disable-next-line no-await-in-loop
		const { value, done } = await reader.read();
		if (done) break;
		size += value.length;
		if (size > MAX_STREAM) {
			reader.cancel().catch(() => {});
			return null;
		}
		parts.push(value);
	}
	if (parts.length === 1) return parts[0];
	const all = new Uint8Array(size);
	let at = 0;
	for (const p of parts) {
		all.set(p, at);
		at += p.length;
	}
	return all;
}

/**
 * Tries every host at once and keeps the first that takes the key. `onMessage` gets each
 * datagram, and each stream whole (`resent`): a message the host sent again.
 * `onClose` is called once, if an open link ends by itself.
 */
export function connectQuic(
	offer: QuicDial,
	onMessage: (data: Uint8Array, resent: boolean) => void,
	onClose: (why: string) => void
): QuicLink {
	const all = new Set<WebTransport>();
	let link: WebTransport | null = null;
	let over = false;
	let claimed = false;
	let settle!: (open: boolean) => void;
	const opened = new Promise<boolean>((resolve) => (settle = resolve));

	function close() {
		over = true;
		clearTimeout(timer);
		for (const wt of all) hangUp(wt);
		all.clear();
		link = null;
		settle(false);
	}
	function lost(wt: WebTransport, why: unknown) {
		if (over || link !== wt) return;
		close();
		onClose(String(why));
	}

	// One read is always waiting, and nothing here waits for anything else: what isn't
	// fetched in time is thrown away by the browser.
	async function datagrams(wt: WebTransport) {
		const reader = wt.datagrams.readable.getReader();
		for (;;) {
			// oxlint-disable-next-line no-await-in-loop
			const { value, done } = await reader.read();
			if (done || link !== wt) return;
			onMessage(value, false);
		}
	}
	async function resent(wt: WebTransport, stream: ReadableStream<Uint8Array>) {
		const message = await readAll(stream);
		if (message && link === wt) onMessage(message, true);
	}
	async function streams(wt: WebTransport) {
		const reader = wt.incomingUnidirectionalStreams.getReader();
		for (;;) {
			// oxlint-disable-next-line no-await-in-loop
			const { value, done } = await reader.read();
			if (done || link !== wt) return;
			// Side by side: a slow one mustn't hold up the next.
			resent(wt, value).catch(() => {});
		}
	}

	function keep(wt: WebTransport) {
		link = wt;
		clearTimeout(timer);
		for (const other of all) if (other !== wt) hangUp(other);
		all.clear();
		all.add(wt);
		wt.closed.then(
			() => lost(wt, 'closed by the host'),
			(e) => lost(wt, e)
		);
		datagrams(wt).catch((e) => lost(wt, e));
		streams(wt).catch((e) => lost(wt, e));
		settle(true);
	}

	// The key works once, so the addresses that answer show it one after the other.
	let turn = Promise.resolve();
	async function attempt(host: string) {
		let wt: WebTransport;
		try {
			wt = dial(host, offer);
		} catch {
			return;
		}
		all.add(wt);
		// Before any arrive.
		const d = wt.datagrams as unknown as Record<string, unknown>;
		for (const name of [
			'incomingHighWaterMark',
			'incomingMaxBufferedDatagrams',
		])
			if (name in d)
				try {
					d[name] = HELD;
				} catch {}
		try {
			await wt.ready;
		} catch {
			all.delete(wt);
			return;
		}
		await (turn = turn.then(() => show(wt)));
	}

	async function show(wt: WebTransport) {
		if (over || link) return;
		claimed = true;
		// Ends whatever `introduce` waits for.
		const late = setTimeout(() => hangUp(wt), REPLY_LIMIT);
		try {
			await introduce(wt, offer.key);
			clearTimeout(late);
			if (!over && !link) keep(wt);
		} catch {
			clearTimeout(late);
			all.delete(wt);
			hangUp(wt);
		}
	}

	async function run() {
		await Promise.all([...new Set(offer.hosts)].map(attempt));
		if (!link) close();
	}

	const timer = setTimeout(close, offer.limit ?? DIAL_LIMIT);
	run().catch(close);
	return { opened, claimed: () => claimed, close };
}
