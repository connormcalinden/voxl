// Each device can use an authenticated socket. The desktop remains the owner
// of the share and the fallback path if a reverse proxy blocks either route.
import { Bin, MEDIA_HEAD, cmd } from './protocol';
import type { FromWorker } from './protocol';

export function uplink(
	post: (m: FromWorker) => void,
	send: (s: string) => void
) {
	let supported = false;
	let skipped = 0;
	let quality = 1;
	let changed = -Infinity;
	let blocked = false;
	let lastKey = -Infinity;
	let dropped = 0;
	let yieldUntil = 0;

	// If the microphone is falling seconds behind, give it room to drain.
	// At the encoder floor even a single keyframe may swamp the link.
	function protectVoice(now: number) {
		if (camera.sharing && now >= yieldUntil) {
			yieldUntil = now + (quality <= 0.15 ? 8000 : 800);
		}
	}

	function requestKey() {
		blocked = true;
		const now = performance.now();
		if (now - lastKey < 500) return;
		lastKey = now;
		post({ t: 'camkf' });
	}

	function channel(path: 'voice' | 'camera') {
		const camera = path === 'camera';
		let socket: WebSocket | null = null;
		let sharing = false;
		let ready = false;
		let nextRetry = Infinity;
		let delay = 500;
		let deadline = Infinity;
		let buffered = 0;
		let ackPhase = 0;
		let ackDue: number | null = null;
		const samples: { at: number; value: number }[] = [];
		let rtt: number | null = null;
		let minRtt = Infinity;
		let intervalStart = 0;
		let floor = Infinity;
		let previous = Infinity;
		let rises = 0;
		let high = 0;
		let late = 0;
		let lastCount = 0;

		function close() {
			const old = socket;
			socket = null;
			ready = false;
			deadline = Infinity;
			buffered = 0;
			ackPhase = 0;
			ackDue = null;
			samples.length = 0;
			intervalStart = performance.now();
			previous = floor = minRtt = Infinity;
			rises = high = 0;
			rtt = null;
			old?.close();
		}
		function share(on: boolean) {
			close();
			sharing = on;
			delay = 500;
			nextRetry = Infinity;
			late = 0;
			if (camera) {
				blocked = false;
				lastKey = -Infinity;
				dropped = 0;
			} else {
				skipped = 0;
				yieldUntil = 0;
			}
		}
		function failed() {
			const wasReady = ready;
			close();
			nextRetry = performance.now() + delay;
			delay = Math.min(delay * 2, 30000);
			if (camera && wasReady) requestKey();
		}

		function attach(url: string, key: string) {
			if (!sharing) return;
			close();
			const dest = new URL(url);
			dest.pathname = dest.pathname.replace(/\/ws$/, '/' + path);
			if (dest.href === url) return;
			let current: WebSocket;
			try {
				current = new WebSocket(dest.href);
			} catch {
				failed();
				return;
			}
			socket = current;
			deadline = performance.now() + 4000;
			nextRetry = Infinity;
			lastCount = 0;
			current.addEventListener('open', () => {
				if (socket === current) current.send(key);
			});
			current.addEventListener('close', () => {
				if (socket === current) failed();
			});
			current.addEventListener('message', ({ data }) => {
				if (socket !== current) return;
				if (!ready) {
					if (data !== 'ready') return failed();
					ready = true;
					deadline = Infinity;
					if (camera) requestKey();
					return;
				}
				const [sent, count] = String(data).split(',').map(Number);
				if (!Number.isFinite(sent) || !Number.isFinite(count)) return failed();
				const now = performance.now();
				// Each ACK covers everything up to the echoed 32-bit timestamp.
				// An older reply still proves progress while a newer one is due.
				if (ackDue !== null && ((sent - ackDue) | 0) >= 0) ackDue = null;
				deadline = ackDue === null ? Infinity : now + 1500;
				delay = 500;
				// Camera ACKs include the upload time of variable-sized frames.
				// Use voice for timing and actual drops/backpressure for video.
				if (!camera) {
					rtt = (Math.floor(now) - sent) >>> 0;
					// Compare with the last second of voice ACKs. A route
					// change must not throttle the camera for the rest of a call.
					while (samples.length && samples[0].at <= now - 1000) samples.shift();
					while (samples.length && samples[samples.length - 1].value >= rtt)
						samples.pop();
					samples.push({ at: now, value: rtt });
					minRtt = samples[0].value;
					// A single keyframe can briefly delay a voice reply. Look
					// for sustained excess or a rising floor across intervals.
					high = rtt > minRtt + 100 ? high + 1 : 0;
					floor = Math.min(floor, rtt);
					if (now - intervalStart >= 400) {
						rises =
							now - intervalStart < 1000 && floor > previous + 2
								? rises + 1
								: 0;
						previous = floor;
						floor = Infinity;
						intervalStart = now;
					}
				}
				if (count > lastCount) {
					late += count - lastCount;
					if (camera) requestKey();
				}
				if (
					!camera &&
					rtt !== null &&
					((rtt > 850 && (high >= 2 || count > lastCount)) ||
						(quality <= 0.15 && count > lastCount && rtt > minRtt + 150))
				)
					protectVoice(now);
				if (count > lastCount || high >= 2 || rises >= 4) adapt('feedback');
				lastCount = count;
			});
		}

		// Drive retries from actual media. No background retries on mute,
		// disconnect or a camera with no consumer. Only a new /ws ticket can
		// attach another socket, never a captured ticket or a new share command.
		function route(now: number) {
			// A socket can also stall before a batch is complete, with the
			// browser unable to flush even one more frame.
			if (ready && socket) {
				const queued = socket.bufferedAmount;
				if (!queued && ackDue === null) deadline = Infinity;
				else if (deadline === Infinity || (camera && queued < buffered))
					deadline = now + 1500;
				buffered = queued;
			}
			// No timely ACK means the RTT samples themselves may be stuck.
			if (ready && !camera && now <= deadline && deadline - now < 650)
				protectVoice(now);
			if (now > deadline) failed();
			if (supported && now >= nextRetry) {
				send(camera ? cmd.renewCamera : cmd.renewVoice);
				nextRetry = now + 4000;
			}
			if (!ready || socket?.readyState !== WebSocket.OPEN) return null;
			return socket;
		}
		return {
			share,
			attach,
			route,
			sent(now: number) {
				// The host ACKs the first packet, then every fifth. No reply
				// is due for a partial batch, a capture pause or a local drop.
				if (ackPhase === 0) ackDue = Math.floor(now) >>> 0;
				ackPhase = (ackPhase + 1) % 5;
				if (ackDue !== null && deadline === Infinity) deadline = now + 1500;
			},
			resume() {
				// An idle camera has no ACKs. Start a new watchdog on the
				// first frame after demand returns, preserving handshake limits.
				if (ready) deadline = Infinity;
			},
			get sharing() {
				return sharing;
			},
			get ready() {
				return ready;
			},
			get late() {
				return late;
			},
			get rtt() {
				return rtt;
			},
			get healthy() {
				return rtt === null || (rises === 0 && rtt < minRtt + 50);
			},
		};
	}

	const voice = channel('voice');
	const camera = channel('camera');

	function adapt(signal: 'feedback' | 'backlog' | 'clear') {
		const now = performance.now();
		// Allow 750 ms for the host to learn a new path and 500 ms for
		// a replacement keyframe. A local backlog needs a faster response.
		const cooldown =
			signal === 'feedback' ? 1250 : signal === 'backlog' ? 700 : 5000;
		if (now - changed < cooldown) return;
		const q =
			signal === 'clear'
				? Math.min(1, quality + 0.1)
				: Math.max(0.1, quality * 0.65);
		if (q !== quality || signal !== 'clear') changed = now;
		if (q === quality) return;
		quality = q;
		post({ t: 'cameraRate', factor: q });
	}

	function media(ws: WebSocket, data: ArrayBuffer, at?: number, head = 0) {
		const payloadLen = data.byteLength - head;
		if (payloadLen <= 0) return false;
		const [type, key] = new Uint8Array(data, head, Math.min(payloadLen, 2));
		const video = type === Bin.Camera;
		if (!video && type !== Bin.MicOpus && type !== Bin.MicPcm) return false;
		const link = video ? camera : voice;
		if (!link.sharing) return true;
		const now = performance.now();
		const age = at == null ? 0 : performance.timeOrigin + now - at;
		const dedicated = link.route(now);
		const target = dedicated ?? ws;
		if (video) {
			const busy =
				now < yieldUntil || target.bufferedAmount > 48 * 1024 || age > 180;
			if (busy || (blocked && !key)) {
				dropped++;
				if (busy) {
					adapt('backlog');
					blocked = true;
				} else requestKey();
				return true;
			}
			blocked = false;
			if (target.bufferedAmount < 4096 && voice.healthy) adapt('clear');
		} else if (
			age > 120 ||
			target.bufferedAmount > (dedicated ? payloadLen * 3 : 8192)
		) {
			skipped++;
			adapt('backlog');
			return true;
		}
		// Original in-band format for older hosts. New hosts also check
		// timestamps on fallback packets to reject reordering across sockets.
		if (!dedicated && !supported) {
			if (head === 0) return false;
			ws.send(new Uint8Array(data, head));
			return true;
		}
		const offset = dedicated ? 0 : 1;
		let frame: Uint8Array;
		if (head >= MEDIA_HEAD) {
			// Write the transport header directly into reserved leading bytes (zero copy).
			const start = head - (4 + offset);
			frame = new Uint8Array(data, start);
			if (!dedicated) frame[0] = Bin.TimedMedia;
			new DataView(data, head - 4, 4).setUint32(0, Math.floor(now));
		} else {
			frame = new Uint8Array(payloadLen + offset + 4);
			if (!dedicated) frame[0] = Bin.TimedMedia;
			new DataView(frame.buffer).setUint32(offset, Math.floor(now));
			frame.set(new Uint8Array(data, head), offset + 4);
		}
		if (dedicated) link.sent(now);
		target.send(frame);
		return true;
	}
	return {
		voice,
		camera,
		capabilities(enabled: boolean) {
			supported = enabled;
		},
		media,
		reset() {
			voice.share(false);
			camera.share(false);
			quality = 1;
			changed = -Infinity;
			supported = false;
		},
		stats: () => ({
			voiceReady: voice.ready,
			voiceRtt: voice.rtt,
			voiceDropped: skipped + voice.late,
			cameraReady: camera.ready,
			cameraPaused: performance.now() < yieldUntil,
			cameraRate: quality,
			cameraDropped: dropped + camera.late,
		}),
	};
}
