// Camera: capture -> H.264 (WebCodecs VideoEncoder) -> server, which shows it to apps on
// the desktop as a camera (src/camera/). Off until the viewer turns it on, each session.
// While no app on the desktop reads the camera the server says so (`want`), and frames
// are captured but not encoded or sent.
import { Bin, cmd } from '../protocol';
import type { CameraConfig } from '../protocol';
import type { App } from './app';
import { el } from './app';

const BITRATE = 1_500_000;
/** A keyframe at least this often (frames), besides the ones the server asks for. */
const KEYFRAME_EVERY = 300;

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
				bitrate: BITRATE,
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

/** Length-prefixed NAL units -> Annex B, with the SPS and PPS before a keyframe. */
function toAnnexB(d: Uint8Array, avc: AvcC, key: boolean): Uint8Array {
	const units: Uint8Array[] = key ? [...avc.params] : [];
	for (let i = 0; i + avc.lengthSize <= d.length;) {
		let len = 0;
		for (let k = 0; k < avc.lengthSize; k++) len = len * 256 + d[i + k];
		i += avc.lengthSize;
		units.push(d.subarray(i, Math.min(i + len, d.length)));
		i += len;
	}
	const out = new Uint8Array(units.reduce((n, u) => n + 4 + u.length, 0));
	let o = 0;
	for (const u of units) {
		out.set([0, 0, 0, 1], o);
		out.set(u, o + 4);
		o += 4 + u.length;
	}
	return out;
}

export function createCamera(app: App) {
	const btn = el<HTMLButtonElement>('cam-btn');
	let config: CameraConfig | null = null;
	/** The camera is on (this viewer has its track and holds the desktop's camera). */
	let on = false;
	/** An app on the desktop reads the camera: encode and send. */
	let want = false;
	let stream: MediaStream | null = null;
	let enc: VideoEncoder | null = null;
	let canvas: OffscreenCanvas | null = null;
	let ctx: OffscreenCanvasRenderingContext2D | null = null;
	let video: HTMLVideoElement | null = null;
	let reader: ReadableStreamDefaultReader<VideoFrame> | null = null;
	let avc: AvcC | null = null;
	let seq = 0;
	let frames = 0;
	let needKey = true;
	let lastAt = -Infinity;
	/** Bumped by stop(), so a start() or capture loop from before it gives up. */
	let session = 0;

	function show() {
		btn.classList.toggle('on', on);
		btn.setAttribute('aria-pressed', String(on));
		if (!btn.classList.contains('err'))
			btn.title = !on
				? 'Turn camera on'
				: want
					? 'Turn camera off (an app on the desktop is using it)'
					: 'Turn camera off (no app on the desktop is using it yet)';
		// While the camera is live the toolbar stays up, as for the microphone.
		app.tools.classList.toggle('cam-on', on);
	}

	function setup(c: CameraConfig | null) {
		config = c;
		const available = !!c && !!navigator.mediaDevices?.getUserMedia;
		app.tools.classList.toggle('cam', available);
		if (!available) stop();
	}

	function onChunk(chunk: EncodedVideoChunk, meta?: EncodedVideoChunkMetadata) {
		const desc = meta?.decoderConfig?.description;
		if (desc)
			avc = parseAvcC(
				desc instanceof ArrayBuffer
					? new Uint8Array(desc)
					: new Uint8Array(desc.buffer, desc.byteOffset, desc.byteLength)
			);
		if (!on || !want) return;
		let data = new Uint8Array(chunk.byteLength);
		chunk.copyTo(data);
		const key = chunk.type === 'key';
		if (avc) data = toAnnexB(data, avc, key);
		const msg = new Uint8Array(5 + data.length);
		msg[0] = key ? 1 : 0;
		new DataView(msg.buffer).setUint32(1, seq >>> 0);
		seq = (seq + 1) >>> 0;
		msg.set(data, 5);
		app.sendBin(Bin.Camera, msg);
	}

	/** Encodes one picture (a camera frame or the hidden video element) if wanted. */
	function encode(source: VideoFrame | HTMLVideoElement, timestamp: number) {
		if (!on || !want || !enc || enc.state !== 'configured' || !config) return;
		// Keep to the rate the desktop takes; drop rather than queue behind the encoder.
		if (timestamp - lastAt < 800_000 / config.fps || enc.encodeQueueSize > 2)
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
	function capture(track: MediaStreamTrack, s: number) {
		if (typeof MediaStreamTrackProcessor !== 'undefined') {
			const r = new MediaStreamTrackProcessor({ track }).readable.getReader();
			reader = r;
			const pump = async () => {
				for (;;) {
					// oxlint-disable-next-line no-await-in-loop
					const { value, done } = await r.read();
					if (done) break;
					// stop() also cancels the reader; this covers a frame already read.
					if (s === session) encode(value, value.timestamp);
					value.close();
				}
			};
			pump().catch(() => {});
			return;
		}
		const v = document.createElement('video');
		v.muted = true;
		v.playsInline = true;
		v.srcObject = stream;
		video = v;
		v.play().catch(() => {});
		const tick = () => {
			if (s !== session) return;
			encode(v, Math.round(performance.now() * 1000));
			if (v.requestVideoFrameCallback) v.requestVideoFrameCallback(tick);
			else setTimeout(tick, 1000 / (config?.fps || 30));
		};
		if (v.requestVideoFrameCallback) v.requestVideoFrameCallback(tick);
		else tick();
	}

	async function start() {
		const c = config;
		if (!c) return;
		btn.classList.remove('err');
		const s = ++session;
		try {
			const encoderConfig = await pickConfig(c);
			const media = await navigator.mediaDevices.getUserMedia({
				audio: false,
				video: {
					width: { ideal: c.w },
					height: { ideal: c.h },
					frameRate: { ideal: c.fps },
				},
			});
			if (s !== session) {
				media.getTracks().forEach((t) => t.stop());
				return;
			}
			stream = media;
			const track = media.getVideoTracks()[0];
			if (!track) throw new Error('no video track');
			// The camera turned off or was unplugged: the desktop's camera goes black.
			track.addEventListener('ended', () => stop());
			enc = new VideoEncoder({
				output: onChunk,
				error: (err) => {
					console.warn('[voxl] camera encoder', err);
					stop();
					btn.classList.add('err');
					btn.title = 'The camera stopped: its video encoder failed';
				},
			});
			enc.configure(encoderConfig);
			canvas = new OffscreenCanvas(c.w, c.h);
			ctx = canvas.getContext('2d', { alpha: false });
			avc = null;
			seq = 0;
			frames = 0;
			needKey = true;
			lastAt = -Infinity;
			on = true;
			want = false; // until the server says an app reads the camera
			app.send(cmd.camera(true));
			capture(track, s);
		} catch (err) {
			console.warn('[voxl] camera unavailable', err);
			stop();
			btn.classList.add('err');
			btn.title =
				err instanceof Unsupported
					? "This browser can't send its camera (no H.264 video encoder)"
					: err instanceof DOMException && err.name === 'NotAllowedError'
						? 'Camera access was blocked'
						: 'No camera available';
		}
		show();
	}

	function stop() {
		session++;
		if (on) app.send(cmd.camera(false));
		on = false;
		want = false;
		reader?.cancel().catch(() => {});
		stream?.getTracks().forEach((t) => t.stop());
		if (video) {
			video.pause();
			video.srcObject = null;
		}
		if (enc && enc.state !== 'closed') {
			try {
				enc.close();
			} catch {}
		}
		reader = null;
		stream = null;
		video = null;
		enc = null;
		canvas = null;
		ctx = null;
		show();
	}

	/** The server's `cam` message: this viewer holds the camera or not, and whether an
	 * app on the desktop is reading it. */
	function onServer(holds: boolean, appWants: boolean) {
		if (!holds) return stop();
		if (!on) return;
		if (appWants && !want) needKey = true;
		want = appWants;
		show();
	}

	btn.addEventListener('click', () => (on ? stop() : start()));
	return {
		setup,
		stop,
		onServer,
		keyframe: () => {
			needKey = true;
		},
	};
}
