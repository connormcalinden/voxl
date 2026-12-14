// Microphone: capture -> Opus (WebCodecs) -> server, which feeds the VM's microphone.
import { Bin, MEDIA_HEAD } from '../protocol';
import type { App } from './app';
import { el } from './app';
import { createDevice } from './device';

const RATE = 48000;

export function createMic(app: App) {
	const meter = el<HTMLMeterElement>('mic-level');
	const dialog = el<HTMLDialogElement>('settings');
	let ctx: AudioContext | null = null;
	let enc: AudioEncoder | null = null;
	let ts = 0;

	async function opusEncoder(
		current: () => boolean
	): Promise<AudioEncoder | null> {
		if (typeof AudioEncoder === 'undefined') return null;
		const base: AudioEncoderConfig = {
			codec: 'opus',
			sampleRate: RATE,
			numberOfChannels: 1,
			bitrate: 32000,
		};
		const voip = {
			...base,
			opus: { frameDuration: 20000, application: 'voip' },
		} as AudioEncoderConfig;
		// Try the VoIP-tuned config first, then the plain one, in order.
		for (const config of [voip, base]) {
			try {
				// oxlint-disable-next-line no-await-in-loop
				if (!(await AudioEncoder.isConfigSupported(config)).supported) continue;
				const e = new AudioEncoder({
					output: (chunk) => {
						if (!current() || ts - chunk.timestamp > 140000) return;
						const b = new Uint8Array(MEDIA_HEAD + 1 + chunk.byteLength);
						b[MEDIA_HEAD] = Bin.MicOpus;
						chunk.copyTo(b.subarray(MEDIA_HEAD + 1));
						app.sendMedia(b.buffer, MEDIA_HEAD);
					},
					error: (err) => console.warn('[voxl] microphone encoder', err),
				});
				e.configure(config);
				return e;
			} catch {}
		}
		return null;
	}

	function onChunk(f: Float32Array<ArrayBuffer>) {
		if (dialog.open) {
			let sum = 0;
			for (const sample of f) sum += sample * sample;
			meter.value = Math.max(
				meter.value * 0.9,
				Math.min(1, Math.sqrt(sum / f.length) * 5)
			);
		}
		if (!device.live) return;
		if (enc && enc.state === 'configured') {
			if (enc.encodeQueueSize > 4) return;
			const data = new AudioData({
				format: 'f32-planar',
				sampleRate: RATE,
				numberOfFrames: f.length,
				numberOfChannels: 1,
				timestamp: ts,
				data: f,
			});
			ts += 20000;
			enc.encode(data);
			data.close();
		} else {
			// No WebCodecs audio encoder (older Safari/Firefox): send 16-bit PCM.
			// MEDIA_HEAD + 1 (6) must stay even for Int16Array byte-offset alignment.
			const b = new Uint8Array(MEDIA_HEAD + 1 + f.length * 2);
			b[MEDIA_HEAD] = Bin.MicPcm;
			const pcm = new Int16Array(b.buffer, MEDIA_HEAD + 1, f.length);
			for (let i = 0; i < f.length; i++)
				pcm[i] = Math.max(-1, Math.min(1, f[i])) * 32767;
			app.sendMedia(b.buffer, MEDIA_HEAD);
		}
	}

	const device = createDevice(app, 'mic', {
		constraints: () => ({
			channelCount: 1,
			echoCancellation: true,
			noiseSuppression: true,
			autoGainControl: true,
		}),
		async prepare(media, current, test) {
			const context = new AudioContext({
				sampleRate: RATE,
				latencyHint: 'interactive',
			});
			ctx = context;
			await context.audioWorklet.addModule('mic.js');
			if (!current()) return;
			const encoder = test ? null : await opusEncoder(current);
			if (!current()) {
				encoder?.close();
				return;
			}
			enc = encoder;
			ts = 0;
			const node = new AudioWorkletNode(context, 'mic-capture', {
				numberOfInputs: 1,
				numberOfOutputs: 0,
				channelCount: 1,
				channelCountMode: 'explicit',
			});
			node.port.addEventListener(
				'message',
				(
					e: MessageEvent<{ samples: Float32Array<ArrayBuffer>; end: number }>
				) => {
					// Discard worklet messages accumulated during a busy tab.
					if (current() && context.currentTime - e.data.end < 0.12)
						onChunk(e.data.samples);
				}
			);
			node.port.start();
			context.createMediaStreamSource(media).connect(node);
			meter.hidden = false;
			if (context.state !== 'running') await context.resume();
		},
		dispose() {
			meter.hidden = true;
			meter.value = 0;
			ctx?.close().catch(() => {});
			if (enc && enc.state !== 'closed') enc.close();
			ctx = null;
			enc = null;
		},
	});
	return device;
}
