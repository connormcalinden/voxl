import { uplink } from './uplink';
// Owns the WebSocket, decodes H.264 with WebCodecs and paints straight onto an
// OffscreenCanvas the moment each frame is decoded (no rAF queueing), or hands the
// frames to the page when it presents them through <video>.
import { exactLayer } from './exact';
import { Bin, cmd, parseVideoHeader, VIDEO_HEADER_BYTES } from './protocol';
import { quicSession } from './quic/session';
import type {
	FromWorker,
	PcmChunk,
	ServerMessage,
	Stats,
	Stripe,
	StripeFrame,
	ToWorker,
} from './protocol';
import { frameTiming } from './timing';

declare const self: DedicatedWorkerGlobalScope;

const noDraw = /nodraw/.test(self.location.search);
const media = uplink(post, send);
const exact = exactLayer();
const timing = frameTiming();
/** Frames per second: the host's limit, and what the page asked for. */
let maxRate: number | undefined;
let askedRate = 0;
const quic = quicSession({
	host: () => new URL(url).hostname,
	send,
	video: onVideo,
	audio: onAudio,
	keyframe: () => requestKeyframe(true),
	log: (s) => post({ t: 'log', s }),
});
let presentToMain = false;
let ws: WebSocket | null = null;
let url = '';
let canvas: OffscreenCanvas | null = null;
let ctx: OffscreenCanvasRenderingContext2D | null = null;
let audioDecoder: AudioDecoder | null = null;
let audioPort: MessagePort | null = null;
let audioTs = 0;
let wantVideo = true;
let wantAudio = false;

// The screen arrives as independent H.264 stripes, one decoder each. A frame is a
// set of stripe updates sharing an id; frames are presented whole and in order.
interface StripeState {
	dec: VideoDecoder | null;
	codec: string | null;
	waitingKey: boolean;
	/** This decoder has given a frame. */
	works: boolean;
	ts: number;
	/** Decoder timestamp -> frame id. */
	ids: Map<number, number>;
}
interface PendingFrame {
	need: number;
	/** Parts still to arrive. */
	due: number;
	got: StripeFrame[];
	t0: number;
}
let layout: Stripe[] = [];
const stripes: StripeState[] = [];
const frames = new Map<number, PendingFrame>();
let newest: PendingFrame | null = null;
/** Frame ids awaiting presentation, oldest first. */
const order: number[] = [];
let kfRequested = 0;
let kfTimer: ReturnType<typeof setTimeout> | undefined;
/** Ask for the software decoder. */
let software = false;
/** The hardware decoder here is one that shows old frames (NVIDIA's on Linux). */
let avoidHardware = false;
let decoderErrorAt = -Infinity;
/** A second decoder error within this long of the last isn't a passing glitch, ms. */
const ERROR_AGAIN = 60_000;
const st = {
	frames: 0,
	bytes: 0,
	decodeMs: 0,
	pipeMs: 0,
	lastReport: performance.now(),
	dropped: 0,
};

// Firefox throws if getContext('2d') is called twice on one canvas; reuse it.
// Fall back to default attrs if the ones below are rejected.
function get2dContext(
	c: OffscreenCanvas
): OffscreenCanvasRenderingContext2D | null {
	if (ctx) return ctx;
	try {
		return c.getContext('2d', { alpha: false, desynchronized: true });
	} catch {
		try {
			return c.getContext('2d');
		} catch {
			return null;
		}
	}
}

function send(s: string) {
	if (ws && ws.readyState === WebSocket.OPEN) ws.send(s);
}
function post(m: FromWorker, transfer: Transferable[] = []) {
	self.postMessage(m, transfer);
}

let retry: number | undefined;
// Mac display switches reject new sockets briefly. Retry at one-second
// intervals first, then back off during longer outages.
let failures = 0;
const CLIP_PART = 64 * 1024;
let clipChunks = false;
let imageParts: Uint8Array[] = [];
let imageSize = 0;
let lastTraffic = 0;
let idleLimit = 10_000;
let rtt: number | null = null;
let micUsed: boolean | null = null;
let encoder: string | null = null;

function disconnected(sock: WebSocket) {
	if (ws !== sock) return;
	ws = null;
	media.reset();
	quic.reset();
	sock.close();
	post({ t: 'status', s: 'closed' });
	resetDecoder();
	if (audioDecoder && audioDecoder.state !== 'closed') audioDecoder.close();
	audioDecoder = null;
	rtt = null;
	micUsed = null;
	encoder = null;
	clipChunks = false;
	imageParts = [];
	imageSize = 0;
	const delay = [1000, 1000, 1000, 1000, 2000, 4000][failures++] ?? 8000;
	retry = setTimeout(connect, delay);
}

function connect() {
	if (ws || !url) return;
	clearTimeout(retry);
	idleLimit = 10_000;
	lastTraffic = performance.now();
	// Whatever upset the hardware decoder may be over: another try costs one keyframe.
	software = avoidHardware;
	decoderErrorAt = -Infinity;
	const sock = new WebSocket(url);
	ws = sock;
	sock.binaryType = 'arraybuffer';
	sock.addEventListener('open', () => {
		if (sock !== ws) return;
		post({ t: 'status', s: 'open' });
		if (exact.on()) send(cmd.exact);
		send(cmd.clipRich);
		send(cmd.video(wantVideo));
		send(cmd.audio(wantAudio));
	});
	sock.addEventListener('close', () => disconnected(sock));
	sock.addEventListener('message', (e: MessageEvent<string | ArrayBuffer>) => {
		if (sock !== ws) return;
		lastTraffic = performance.now();
		if (typeof e.data === 'string') return onText(e.data);
		const b = new Uint8Array(e.data);
		switch (b[0]) {
			case Bin.Video:
				quic.websocket();
				onVideo(b);
				break;
			case Bin.Clear:
				exact.clear(b);
				break;
			case Bin.Patch: {
				st.bytes += b.length;
				void exact.patch(b);
				const id = new DataView(e.data).getUint32(2);
				send(cmd.received(id));
				// Acknowledged in turn: an ack covers every frame before it.
				frames.set(id, { need: 0, due: 0, got: [], t0: 0 });
				order.push(id);
				flush();
				break;
			}
			case Bin.Audio:
				onAudio(b);
				break;
			case Bin.Cursor:
				post({ t: 'cursor', buf: e.data }, [e.data]);
				break;
			case Bin.ClipPart:
			case Bin.ClipRich:
			case Bin.ClipImage: {
				const t = b[0] === Bin.ClipRich ? 'clipRich' : 'clipImage';
				if (b[0] !== Bin.ClipPart && !imageSize) {
					post({ t, buf: e.data }, [e.data]);
					break;
				}
				if (
					!clipChunks ||
					b.length < 2 ||
					b.length > CLIP_PART + 1 ||
					imageSize + b.length - 1 > 15 * 1024 * 1024 ||
					(b[0] === Bin.ClipPart && b.length !== CLIP_PART + 1)
				)
					return disconnected(sock);
				imageParts.push(b.subarray(1));
				imageSize += b.length - 1;
				if (b[0] === Bin.ClipPart) {
					// During a long download pings may be queued behind the PNG.
					send(cmd.clipChunks);
					break;
				}
				const image = new Uint8Array(imageSize + 1);
				image[0] = b[0];
				let offset = 1;
				for (const part of imageParts) {
					image.set(part, offset);
					offset += part.length;
				}
				imageParts = [];
				imageSize = 0;
				post({ t, buf: image.buffer }, [image.buffer]);
				break;
			}
		}
	});
}

function onText(s: string) {
	let m: ServerMessage;
	try {
		m = JSON.parse(s);
	} catch {
		return;
	}
	if (m.t === 'voice' || m.t === 'webcam') {
		(m.t === 'voice' ? media.voice : media.camera).attach(url, m.key);
		return;
	}
	if (m.t === 'quic') return quic.offer(m);
	if (m.t === 'quicEpoch') return quic.epoch(m.seq);
	if (m.t === 'mic' && !m.on) media.voice.share(false);
	if (m.t === 'cam') {
		if (!m.on) media.camera.share(false);
		else if (m.want) media.camera.resume();
	}
	if (m.t === 'ping') {
		rtt = m.rtt || null;
		timing.rtt(m.rtt ?? 0);
		micUsed = m.micUsed ?? null;
		encoder = m.encoder ?? null;
		send(cmd.pong(m.s));
		quic.ping(m.rtt, m.quic);
		return;
	}
	if (m.t === 'close') {
		if (ws) disconnected(ws);
		return;
	}
	if (m.t === 'hello' && canvas) {
		failures = 0;
		maxRate = m.maxFrameRate;
		timing.rate(maxRate, askedRate);
		clipChunks = !!m.clipChunks;
		if (m.readOnly) media.reset();
		else media.capabilities(!!m.mediaUplinks);
		// Older hosts send an entire clipboard image in a single message.
		idleLimit = clipChunks ? 10_000 : 60_000;
		if (clipChunks) send(cmd.clipChunks);
		if (canvas.width !== m.w || canvas.height !== m.h) {
			canvas.width = m.w;
			canvas.height = m.h;
		}
		ctx = get2dContext(canvas);
		exact.reset(m.w, m.h);
		layout = m.stripes && m.stripes.length ? m.stripes : [[0, m.h]];
		resetDecoder();
		endTracks();
		quic.hello();
	}
	if (m.t === 'hello') hellos++;
	post(m);
}

function resetDecoder() {
	// Only the stripes something came for are there.
	for (const sd of stripes)
		if (sd?.dec && sd.dec.state !== 'closed') {
			try {
				sd.dec.close();
			} catch {}
		}
	stripes.length = 0;
	for (const f of frames.values()) for (const g of f.got) g.frame.close();
	for (const g of early.splice(0)) g.frame.close();
	frames.clear();
	order.length = 0;
	timing.reset();
}

function requestKeyframe(always = false) {
	const now = performance.now();
	const wait = kfRequested + 500 - now;
	if (always || wait < 0) {
		kfRequested = now;
		send(cmd.keyframe);
		return;
	}
	// The screen may go still before another frame would ask again.
	kfTimer ??= setTimeout(() => {
		kfTimer = undefined;
		if (!layout.every((_, i) => stripes[i] && !stripes[i].waitingKey))
			requestKeyframe();
	}, wait + 1);
}

const hex2 = (x: number) => x.toString(16).padStart(2, '0');

/** avc1.PPCCLL from the first SPS in an Annex-B keyframe. */
function codecFromSps(d: Uint8Array): string | null {
	for (let i = 0; i + 4 < d.length; i++) {
		if (
			d[i] === 0 &&
			d[i + 1] === 0 &&
			d[i + 2] === 1 &&
			(d[i + 3] & 0x1f) === 7
		) {
			return 'avc1.' + hex2(d[i + 4]) + hex2(d[i + 5]) + hex2(d[i + 6]);
		}
	}
	return null;
}

function stripeState(i: number): StripeState {
	return (
		stripes[i] ||
		(stripes[i] = {
			dec: null,
			codec: null,
			waitingKey: true,
			works: false,
			ts: 0,
			ids: new Map(),
		})
	);
}

/**
 * NVIDIA's driver for VA-API shows old frames. Chromium uses it only when told to with a
 * flag, so look at the graphics card only if there is hardware decoding at all: other
 * cards' saves a laptop's battery, and at 4K the picture needs it.
 */
async function checkHardware() {
	const { platform } = navigator;
	if (!platform.startsWith('Linux') || /Android/.test(navigator.userAgent))
		return;
	const { supported } = await VideoDecoder.isConfigSupported({
		codec: 'avc1.640034',
		hardwareAcceleration: 'prefer-hardware',
	});
	if (!supported) return;
	const gl = new OffscreenCanvas(1, 1).getContext('webgl');
	const info = gl?.getExtension('WEBGL_debug_renderer_info');
	const card = String(info && gl?.getParameter(info.UNMASKED_RENDERER_WEBGL));
	gl?.getExtension('WEBGL_lose_context')?.loseContext();
	if (!/nvidia/i.test(card)) return;
	avoidHardware = software = true;
	if (!stripes.length) return;
	resetDecoder();
	requestKeyframe(true);
}

function makeDecoder(i: number, codec: string): VideoDecoder {
	const sd = stripeState(i);
	sd.works = false;
	const dec = new VideoDecoder({
		output: (frame) => {
			sd.works = true;
			const id = sd.ids.get(frame.timestamp);
			sd.ids.delete(frame.timestamp);
			const f = id === undefined ? undefined : frames.get(id);
			if (id === undefined || !f) {
				frame.close();
				return;
			}
			f.got.push({ id, i, y: layout[i] ? layout[i][0] : 0, frame });
			timing.decoded(id, performance.now());
			flush();
		},
		error: (e) => {
			post({ t: 'log', s: `stripe ${i} decoder error: ${e.message}` });
			// A broken hardware decoder fails on every keyframe, for good. Try the other kind
			// if this one never worked or keeps failing; a glitch only needs a keyframe.
			const now = performance.now();
			if (!sd.works || now - decoderErrorAt < ERROR_AGAIN) software = !software;
			decoderErrorAt = now;
			resetDecoder();
			requestKeyframe();
		},
	});
	dec.configure({
		codec,
		optimizeForLatency: true,
		hardwareAcceleration: software ? 'prefer-software' : 'no-preference',
	});
	return dec;
}

interface Out {
	writer: WritableStreamDefaultWriter<VideoFrame>;
	writing: boolean;
	next: StripeFrame | null;
}
/** One <video> track per stripe, once the page has built them for this layout. */
let outs: Out[] = [];
/** The newest frame of each stripe that came before them. */
let early: StripeFrame[] = [];
/** Hellos passed to the page, which answers each with its tracks. */
let hellos = 0;

/** The page is building new tracks: end the old ones. */
function endTracks() {
	for (const o of outs) {
		o.next?.frame.close();
		o.next = null;
		o.writer.close().catch(() => {});
	}
	outs = [];
}

/** The tracks can't be written from here: draw on the canvas instead. */
function useCanvas(why: string) {
	if (!presentToMain) return;
	post({ t: 'log', s: 'drawing on the canvas: ' + why });
	presentToMain = false;
	endTracks();
	draw(early.splice(0));
	post({ t: 'canvas' });
	requestKeyframe(true);
}

// At most one write in flight per track; a newer frame replaces a waiting one.
function write(o: Out, g: StripeFrame) {
	if (o.writing) {
		o.next?.frame.close();
		o.next = g;
		return;
	}
	o.writing = true;
	timing.shown(g.id, performance.now());
	o.writer
		.write(g.frame)
		.catch((e) => {
			if (outs.includes(o)) useCanvas(String(e));
		})
		.finally(() => {
			// The track closes frames it takes, but not ones it refuses or gets a copy of.
			g.frame.close();
			o.writing = false;
			const next = o.next;
			o.next = null;
			if (next) write(o, next);
		});
}

function draw(parts: StripeFrame[]) {
	for (const g of parts) {
		if (ctx && !noDraw) ctx.drawImage(g.frame, 0, g.y);
		g.frame.close();
		timing.shown(g.id, performance.now());
	}
}

function present(parts: StripeFrame[]) {
	if (!presentToMain) return draw(parts);
	if (!outs.length) {
		for (const g of parts) {
			const at = early.findIndex((o) => o.i === g.i);
			if (at >= 0) early.splice(at, 1)[0].frame.close();
			early.push(g);
		}
		return;
	}
	for (const g of parts) {
		const o = outs[g.i];
		if (o) write(o, g);
		else g.frame.close();
	}
}

/** Present every complete frame at the head of the queue. */
function flush() {
	while (order.length) {
		const id = order[0];
		const f = frames.get(id);
		if (f && f.got.length < f.need) return;
		order.shift();
		frames.delete(id);
		if (!f) continue;
		if (f.got.length) present(f.got);
		send(cmd.ack(id));
		if (!f.t0) continue;
		st.frames++;
		st.decodeMs += performance.now() - f.t0;
	}
}

function onVideo(b: Uint8Array) {
	const h = parseVideoHeader(b);
	const data = b.subarray(VIDEO_HEADER_BYTES);
	st.bytes += b.length;
	let f = frames.get(h.frame);
	if (!f) {
		// Parts come in order: what an earlier frame still lacks was from before a reset.
		if (newest) {
			newest.need -= newest.due;
			newest.due = 0;
		}
		newest = f = {
			need: h.parts,
			due: h.parts,
			got: [],
			t0: performance.now(),
		};
		frames.set(h.frame, f);
		order.push(h.frame);
		st.pipeMs += h.pipe / 10;
	}
	if (--f.due === 0) {
		send(cmd.received(h.frame));
		timing.arrived(h.frame, h.pipe / 10, performance.now());
	}
	const sd = stripeState(h.stripe);
	if (sd.waitingKey && !h.key) {
		f.need--;
		st.dropped++;
		requestKeyframe();
		flush();
		return;
	}
	if (h.key) {
		const codec = codecFromSps(data) || 'avc1.640034';
		if (!sd.dec || sd.dec.state === 'closed' || codec !== sd.codec) {
			if (sd.dec && sd.dec.state !== 'closed') {
				try {
					sd.dec.close();
				} catch {}
			}
			sd.codec = codec;
			sd.ids.clear();
			try {
				sd.dec = makeDecoder(h.stripe, codec);
			} catch (e) {
				post({ t: 'log', s: 'configure failed ' + e });
				f.need--;
				flush();
				return;
			}
		}
		sd.waitingKey = false;
	}
	const ts = ++sd.ts;
	sd.ids.set(ts, h.frame);
	try {
		sd.dec!.decode(
			new EncodedVideoChunk({
				type: h.key ? 'key' : 'delta',
				timestamp: ts,
				data,
			})
		);
	} catch (e) {
		post({ t: 'log', s: 'decode threw ' + e });
		resetDecoder();
		requestKeyframe();
	}
}

function onAudio(b: Uint8Array) {
	const port = audioPort;
	if (!port || typeof AudioDecoder === 'undefined') return;
	if (!audioDecoder) {
		audioDecoder = new AudioDecoder({
			output: (ad) => {
				const n = ad.numberOfFrames;
				const chunk: PcmChunk = {
					l: new Float32Array(n),
					r: new Float32Array(n),
				};
				ad.copyTo(chunk.l, { planeIndex: 0, format: 'f32-planar' });
				if (ad.numberOfChannels > 1)
					ad.copyTo(chunk.r, { planeIndex: 1, format: 'f32-planar' });
				else chunk.r.set(chunk.l);
				ad.close();
				port.postMessage(chunk, [chunk.l.buffer, chunk.r.buffer]);
			},
			error: () => {
				audioDecoder = null;
			},
		});
		audioDecoder.configure({
			codec: 'opus',
			sampleRate: 48000,
			numberOfChannels: 2,
		});
	}
	audioTs += 10000;
	try {
		audioDecoder.decode(
			new EncodedAudioChunk({
				type: 'key',
				timestamp: audioTs,
				data: b.subarray(1),
			})
		);
	} catch {}
}

setInterval(() => {
	const now = performance.now();
	// The server pings even with video paused. Recover if TCP never reports a close.
	if (ws && now - lastTraffic > idleLimit) disconnected(ws);
	const dt = (now - st.lastReport) / 1000;
	const n = st.frames;
	const stats: Stats = {
		t: 'stats',
		...media.stats(),
		...quic.stats(),
		rtt,
		micUsed,
		encoder,
		fps: n / dt,
		kbps: (st.bytes * 8) / 1000 / dt,
		decodeMs: n ? st.decodeMs / n : 0,
		pipeMs: n ? st.pipeMs / n : 0,
		delay: timing.report(now),
		codec: stripes[0]?.codec ?? null,
		stripes: layout.length,
		dropped: st.dropped,
		queue: order.length,
	};
	post(stats);
	st.frames = 0;
	st.bytes = 0;
	st.decodeMs = 0;
	st.pipeMs = 0;
	st.lastReport = now;
}, 1000);

self.addEventListener('message', (e: MessageEvent<ToWorker>) => {
	const m = e.data;
	switch (m.t) {
		case 'init':
			canvas = m.canvas;
			exact.attach(m.exact);
			url = m.url;
			presentToMain = m.presentToMain;
			ctx = get2dContext(canvas);
			connect();
			checkHardware().catch(() => {});
			break;
		case 'tracks':
			// Tracks for an earlier hello are for <video>s already gone.
			if (m.hello !== hellos || !presentToMain) {
				for (const t of m.tracks) t.close().catch(() => {});
				break;
			}
			if (!m.tracks.length) {
				useCanvas('the tracks could not be sent to the worker');
				break;
			}
			endTracks();
			outs = m.tracks.map((t) => ({
				writer: t.getWriter(),
				writing: false,
				next: null,
			}));
			present(early.splice(0));
			break;
		case 'direct':
			quic.allow(m.on, m.trusted, m.ask);
			break;
		case 'retry':
			connect();
			break;
		case 'send':
			if (m.d === cmd.mic(true) || m.d === cmd.mic(false))
				media.voice.share(m.d === cmd.mic(true));
			if (m.d === cmd.camera(true) || m.d === cmd.camera(false))
				media.camera.share(m.d === cmd.camera(true));
			if (m.d.startsWith('fr,')) {
				askedRate = Number(m.d.slice(3));
				timing.rate(maxRate, askedRate);
			}
			send(m.d);
			break;
		case 'sendBin':
			if (!ws || ws.readyState !== WebSocket.OPEN) break;
			if (media.media(ws, m.d, m.at, m.head)) break;
			if (
				clipChunks &&
				m.d.byteLength > CLIP_PART + 1 &&
				new Uint8Array(m.d)[0] === Bin.ClipImageUp
			) {
				// Queue every part synchronously so the paste shortcut follows
				// the last part. WebSocket.send copies the bytes before returning.
				for (let start = 1; start < m.d.byteLength; start += CLIP_PART) {
					const part = new Uint8Array(m.d.slice(start - 1, start + CLIP_PART));
					part[0] =
						start + CLIP_PART < m.d.byteLength
							? Bin.ClipPartUp
							: Bin.ClipImageUp;
					ws.send(part);
				}
			} else ws.send(m.d);
			break;
		case 'video':
			if (wantVideo !== m.on) {
				wantVideo = m.on;
				if (m.on) resetDecoder();
				// Clears don't come while the page is hidden.
				exact.clear();
				send(cmd.video(m.on));
			}
			break;
		case 'audioPort':
			audioPort = m.port;
			wantAudio = true;
			send(cmd.audio(true));
			break;
	}
});

// Only the tracks are of a kind a browser may fail to receive.
self.addEventListener('messageerror', () =>
	useCanvas('the tracks could not be received')
);
