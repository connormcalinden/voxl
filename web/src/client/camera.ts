// Camera: capture -> H.264 (WebCodecs VideoEncoder) -> server, which shows it to apps on
// the desktop as a camera (src/camera/). Off until the viewer turns it on, each session.
// While no app on the desktop reads the camera the server says so (`want`), and frames
// are captured but not encoded or sent.
import { Bin, MEDIA_HEAD } from '../protocol';
import type { CameraConfig } from '../protocol';
import type { App } from './app';
import { el } from './app';
import { createDevice, preference, remember } from './device';

/** A keyframe at least this often (frames) as a safety net; explicit `camkf` handles joins/drops. */
const KEYFRAME_EVERY = 900;

class Unsupported extends Error {}

/** H.264 configs to try, in order: Constrained Baseline, Baseline, Main; Annex B first. */
function configs(c: CameraConfig): VideoEncoderConfig[] {
	const level = c.w * c.h > 1280 * 720 ? '28' : '1F';
	const out: VideoEncoderConfig[] = [];
	for (const profile of ['42E0', '4200', '4D40'])
		for (const format of ['annexb', 'avc'] as const)
			out.push({
				codec: `avc1.${profile}${level}`,
				width: c.w,
				height: c.h,
				bitrate: c.h > 720 ? 3_000_000 : c.h < 720 ? 800_000 : 1_500_000,
				framerate: c.fps,
				latencyMode: 'realtime',
				avc: { format },
			});
	return out;
}

async function pickConfig(c: CameraConfig): Promise<VideoEncoderConfig> {
	if (typeof VideoEncoder === 'undefined' || typeof VideoFrame === 'undefined')
		throw new Unsupported('no WebCodecs video encoder');
	for (const config of configs(c)) {
		try {
			// oxlint-disable-next-line no-await-in-loop
			if ((await VideoEncoder.isConfigSupported(config)).supported)
				return config;
		} catch {}
	}
	throw new Unsupported('no H.264 encoder');
}

/** SPS and PPS from an avcC record, and the NAL length size (`avc` format output). */
interface AvcC {
	params: Uint8Array[];
	lengthSize: number;
}

function parseAvcC(d: Uint8Array): AvcC | null {
	if (d.length < 6) return null;
	const params: Uint8Array[] = [];
	let i = 5;
	// The SPS count (low 5 bits), the SPSs, then the PPS count and the PPSs.
	for (const mask of [0x1f, 0xff]) {
		if (i >= d.length) return null;
		const n = d[i++] & mask;
		for (let k = 0; k < n; k++) {
			if (i + 2 > d.length) return null;
			const len = (d[i] << 8) | d[i + 1];
			i += 2;
			if (i + len > d.length) return null;
			params.push(d.subarray(i, i + len));
			i += len;
		}
	}
	return { params, lengthSize: (d[4] & 3) + 1 };
}

/** Length-prefixed NAL units -> Annex B, with `prefix` leading bytes reserved for headers. */
function toAnnexB(
	d: Uint8Array,
	avc: AvcC,
	key: boolean,
	prefix: number
): Uint8Array<ArrayBuffer> {
	const units: Uint8Array[] = key ? [...avc.params] : [];
	for (let i = 0; i + avc.lengthSize <= d.length;) {
		let len = 0;
		for (let k = 0; k < avc.lengthSize; k++) len = len * 256 + d[i + k];
		i += avc.lengthSize;
		units.push(d.subarray(i, Math.min(i + len, d.length)));
		i += len;
	}
	const out = new Uint8Array(
		prefix + units.reduce((n, u) => n + 4 + u.length, 0)
	);
	let o = prefix;
	for (const u of units) {
		out.set([0, 0, 0, 1], o);
		out.set(u, o + 4);
		o += 4 + u.length;
	}
	return out;
}

export function createCamera(app: App) {
	const quality = el<HTMLSelectElement>('cam-quality');
	quality.value = preference('camera-height', '720');
	if (!quality.value) quality.value = '720';
	let host: CameraConfig | null = null;
	let config: CameraConfig | null = null;
	/** The camera is on (this viewer has its track and holds the desktop's camera). */
	let on = false;
	/** An app on the desktop reads the camera: encode and send. */
	let want = false;

	let enc: VideoEncoder | null = null;
	let base: VideoEncoderConfig | null = null;
	let factor = 1;
	function rate(next: number) {
		factor = next;
		if (!base || !enc || enc.state === 'closed') return;
		// Loss recovery requests its own keyframe. A bitrate adjustment
		// alone should not force another full frame onto a busy link.
		enc.configure({
			...base,
			bitrate: Math.max(180000, Math.round(base.bitrate! * factor)),
			framerate: Math.max(10, Math.round(config!.fps * Math.sqrt(factor))),
		});
	}
	let canvas: OffscreenCanvas | null = null;
	let ctx: OffscreenCanvasRenderingContext2D | null = null;
	let video: HTMLVideoElement | null = null;
	let reader: ReadableStreamDefaultReader<VideoFrame> | null = null;
	let avc: AvcC | null = null;
	let seq = 0;
	let frames = 0;
	let needKey = true;
	let lastAt = -Infinity;
	function setup(c: CameraConfig | null) {
		host = c;
		if (!c) factor = 1;
		quality.hidden = !c?.flexible;
		device.setup(!!c);
	}

	function onChunk(chunk: EncodedVideoChunk, meta?: EncodedVideoChunkMetadata) {
		const desc = meta?.decoderConfig?.description;
		if (desc)
			avc = parseAvcC(
				ArrayBuffer.isView(desc)
					? new Uint8Array(desc.buffer, desc.byteOffset, desc.byteLength)
					: new Uint8Array(desc)
			);
		if (!on || !want) return;
		const key = chunk.type === 'key';
		const prefix = MEDIA_HEAD + 6;
		let msg: Uint8Array<ArrayBuffer>;
		if (avc) {
			const raw = new Uint8Array(chunk.byteLength);
			chunk.copyTo(raw);
			msg = toAnnexB(raw, avc, key, prefix);
		} else {
			msg = new Uint8Array(prefix + chunk.byteLength);
			chunk.copyTo(msg.subarray(prefix));
		}
		msg[MEDIA_HEAD] = Bin.Camera;
		msg[MEDIA_HEAD + 1] = key ? 1 : 0;
		new DataView(msg.buffer).setUint32(MEDIA_HEAD + 2, seq >>> 0);
		seq = (seq + 1) >>> 0;
		app.sendMedia(msg.buffer, MEDIA_HEAD);
	}

	/** Encodes one picture (a camera frame or the hidden video element) if wanted. */
	function encode(source: VideoFrame | HTMLVideoElement, timestamp: number) {
		if (!on || !want || !enc || enc.state !== 'configured' || !config) return;
		// Keep to the rate the desktop takes; drop rather than queue behind the encoder.
		if (
			timestamp - lastAt <
				800_000 / Math.max(10, config.fps * Math.sqrt(factor)) ||
			enc.encodeQueueSize > 2
		)
			return;
		const w =
			source instanceof VideoFrame ? source.displayWidth : source.videoWidth;
		const h =
			source instanceof VideoFrame ? source.displayHeight : source.videoHeight;
		if (!w || !h) return;
		lastAt = timestamp;
		let frame: VideoFrame;
		if (source instanceof VideoFrame && w === config.w && h === config.h) {
			frame = new VideoFrame(source, { timestamp });
		} else {
			// Scaled to the desktop camera's size, letterboxed if the shape differs.
			if (!canvas || !ctx) return;
			const s = Math.min(config.w / w, config.h / h);
			const dw = Math.round(w * s);
			const dh = Math.round(h * s);
			ctx.fillStyle = '#000';
			ctx.fillRect(0, 0, config.w, config.h);
			ctx.drawImage(source, (config.w - dw) >> 1, (config.h - dh) >> 1, dw, dh);
			frame = new VideoFrame(canvas, { timestamp });
		}
		const keyFrame = needKey || frames % KEYFRAME_EVERY === 0;
		needKey = false;
		frames++;
		try {
			enc.encode(frame, { keyFrame });
		} catch (err) {
			console.warn('[voxl] camera encode', err);
		}
		frame.close();
	}

	/** Feeds camera frames to encode(): from the track itself where the browser can
	 * (Chromium), else from a hidden video element. */
	function capture(stream: MediaStream, current: () => boolean) {
		if (typeof MediaStreamTrackProcessor !== 'undefined') {
			const r = new MediaStreamTrackProcessor({
				track: stream.getVideoTracks()[0],
			}).readable.getReader();
			reader = r;
			const pump = async () => {
				for (;;) {
					// oxlint-disable-next-line no-await-in-loop
					const { value, done } = await r.read();
					if (done) break;
					// stop() also cancels the reader; this covers a frame already read.
					try {
						if (current()) encode(value, value.timestamp);
					} finally {
						value.close();
					}
				}
			};
			pump().catch(() => {
				if (current()) device.stop('Camera capture interrupted');
			});
			return;
		}
		const v = document.createElement('video');
		v.muted = true;
		v.playsInline = true;
		v.srcObject = stream;
		video = v;
		v.play().catch(() => {});
		const tick = () => {
			if (!current()) return;
			encode(v, Math.round(performance.now() * 1000));
			if (v.requestVideoFrameCallback) v.requestVideoFrameCallback(tick);
			else setTimeout(tick, 1000 / (config?.fps || 30));
		};
		if (v.requestVideoFrameCallback) v.requestVideoFrameCallback(tick);
		else tick();
	}

	const device = createDevice(app, 'cam', {
		constraints() {
			const c = { ...host! };
			if (c.flexible) {
				c.h = Number(quality.value);
				c.w = c.h === 480 ? 854 : c.h === 1080 ? 1920 : 1280;
			}
			config = c;
			return {
				width: { ideal: c.w },
				height: { ideal: c.h },
				frameRate: { ideal: c.fps },
			};
		},
		async prepare(media, current, test) {
			if (test) return;
			const c = config!;
			let encoderConfig;
			try {
				encoderConfig = await pickConfig(c);
			} catch (err) {
				if (err instanceof Unsupported)
					throw new DOMException(
						'No compatible H.264 encoder',
						'NotSupportedError'
					);
				throw err;
			}
			if (!current()) return;
			enc = new VideoEncoder({
				output: (chunk, meta) => {
					if (current()) onChunk(chunk, meta);
				},
				error: () => {
					if (current()) device.stop('Video encoder failed');
				},
			});
			base = encoderConfig;
			rate(factor);
			canvas = new OffscreenCanvas(c.w, c.h);
			ctx = canvas.getContext('2d', { alpha: false });
			avc = null;
			seq = 0;
			frames = 0;
			needKey = true;
			lastAt = -Infinity;
			on = true;
			want = false;
			capture(media, current);
		},
		dispose() {
			on = want = false;
			reader?.cancel().catch(() => {});
			if (video) {
				video.pause();
				video.srcObject = null;
			}
			if (enc && enc.state !== 'closed') enc.close();
			reader = null;
			video = null;
			enc = null;
			base = null;
			canvas = null;
			ctx = null;
		},
	});
	quality.addEventListener('change', () => {
		remember('camera-height', quality.value);
		device.restart();
	});

	function onServer(holds: boolean, appWants: boolean) {
		if (!device.live) return;
		if (!holds) return device.stop();
		if (appWants && !want) needKey = true;
		want = appWants;
		device.describe(want ? 'In use by an app' : 'Ready · no app using it');
	}

	return {
		setup,
		device,
		onServer,
		rate,
		keyframe: () => {
			needKey = true;
		},
	};
}
