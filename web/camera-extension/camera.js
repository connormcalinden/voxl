// Main world, before Meet caches the media APIs. Only explicitly
// selected Voxl devices get synthetic tracks. All other inputs stay native.
(() => {
	const canGenerateVideo =
		!!window.MediaStreamTrackGenerator && !!window.VideoFrame;
	const devices = navigator.mediaDevices;
	if (
		!devices ||
		!window.VideoDecoder ||
		(!canGenerateVideo && !HTMLCanvasElement.prototype.captureStream)
	)
		return;

	const deviceId = 'voxl-camera-v1';
	const groupId = 'voxl-video';
	const label = 'Voxl Camera';
	const width = 1280;
	const height = 720;
	const frameRate = 30;
	const settings = {
		deviceId,
		groupId,
		width,
		height,
		frameRate,
		aspectRatio: width / height,
	};
	const info = { deviceId, groupId, label, kind: 'videoinput' };
	const capabilities = () => ({
		deviceId,
		groupId,
		width: { min: 854, max: 1920 },
		height: { min: 480, max: 1080 },
		frameRate: { min: 1, max: frameRate },
		aspectRatio: { min: width / height, max: width / height },
	});
	const enumerate = devices.enumerateDevices.bind(devices);
	const capture = devices.getUserMedia.bind(devices);
	const tracks = new Set();
	let videoGen;
	let videoWriter;
	let videoWriting = false;
	let videoNext;
	let canvas;
	let context;
	let blackCanvas;
	let decoder;
	let next;
	let idle;
	let lastRequest = -Infinity;

	function ensureCanvas() {
		if (!canvas) {
			canvas = document.createElement('canvas');
			canvas.width = width;
			canvas.height = height;
			context = canvas.getContext('2d', { alpha: false });
		}
	}

	function writeVideo(frame) {
		if (!videoWriter) {
			frame.close();
			return;
		}
		if (videoWriting) {
			videoNext?.close();
			videoNext = frame;
			return;
		}
		videoWriting = true;
		const active = videoWriter;
		active
			.write(frame)
			.catch(() => {})
			.finally(() => {
				frame.close();
				if (videoWriter !== active) return;
				videoWriting = false;
				const pending = videoNext;
				if (pending) {
					videoNext = undefined;
					writeVideo(pending);
				}
			});
	}

	function writeBlack() {
		if (canGenerateVideo) {
			if (!videoWriter) return;
			if (!blackCanvas) blackCanvas = document.createElement('canvas');
			if (
				blackCanvas.width !== settings.width ||
				blackCanvas.height !== settings.height
			) {
				blackCanvas.width = settings.width;
				blackCanvas.height = settings.height;
			}
			const bc = blackCanvas.getContext('2d', { alpha: false });
			bc.fillStyle = 'black';
			bc.fillRect(0, 0, blackCanvas.width, blackCanvas.height);
			writeVideo(
				new VideoFrame(blackCanvas, {
					timestamp: Math.round(performance.now() * 1000),
				})
			);
			return;
		}
		if (!context) return;
		context.fillStyle = 'black';
		context.fillRect(0, 0, canvas.width, canvas.height);
		for (const track of tracks) track.requestFrame?.();
	}

	function request(action) {
		window.postMessage({ voxlCameraRequest: action }, location.origin);
	}

	function reset() {
		if (decoder && decoder.state !== 'closed') decoder.close();
		decoder = undefined;
		next = undefined;
		videoNext?.close();
		videoNext = undefined;
		clearTimeout(idle);
		writeBlack();
	}

	function closeVideo() {
		const activeWriter = videoWriter;
		const activeGen = videoGen;
		videoGen = undefined;
		videoWriter = undefined;
		videoWriting = false;
		reset();
		activeWriter?.close().catch(() => {});
		activeGen?.stop();
		request('stop');
	}

	function recover() {
		reset();
		if (performance.now() - lastRequest > 500) {
			lastRequest = performance.now();
			request('kf');
		}
	}

	// Avoid a callback and intermediate allocation per byte of every frame.
	function decodeBytes(encoded) {
		if (Uint8Array.fromBase64) return Uint8Array.fromBase64(encoded);
		const raw = atob(encoded);
		const bytes = new Uint8Array(raw.length);
		for (let i = 0; i < bytes.length; i++) bytes[i] = raw.charCodeAt(i);
		return bytes;
	}
	function receive(encoded) {
		if (encoded === 'reset') return reset();
		if (encoded.length > 1400000) return;
		const msg = decodeBytes(encoded);
		if (msg.length <= 6 || msg[0] !== 0x14 || msg[1] > 1) return;
		const key = msg[1] === 1;
		const seq = new DataView(msg.buffer).getUint32(2);
		if ((!key && seq !== next) || decoder?.decodeQueueSize > 4)
			return recover();
		if (!decoder) {
			decoder = new VideoDecoder({
				output(frame) {
					const w = frame.displayWidth;
					const h = frame.displayHeight;
					if (w >= 16 && w <= 1920 && h >= 16 && h <= 1080) {
						settings.width = w;
						settings.height = h;
						settings.aspectRatio = w / h;
					}
					clearTimeout(idle);
					idle = setTimeout(recover, 2500);
					if (canGenerateVideo) {
						writeVideo(frame);
						return;
					}
					try {
						ensureCanvas();
						if (
							canvas.width !== settings.width ||
							canvas.height !== settings.height
						) {
							canvas.width = settings.width;
							canvas.height = settings.height;
						}
						context.drawImage(frame, 0, 0, canvas.width, canvas.height);
					} finally {
						frame.close();
					}
				},
				error: recover,
			});
			// Read profile, compatibility and level from the Annex B SPS.
			let codec = 'avc1.42E01F';
			for (let i = 6; i + 6 < msg.length; i++) {
				if (
					msg[i] === 0 &&
					msg[i + 1] === 0 &&
					msg[i + 2] === 1 &&
					(msg[i + 3] & 31) === 7
				) {
					codec =
						'avc1.' +
						Array.from(msg.subarray(i + 4, i + 7), (b) =>
							b.toString(16).padStart(2, '0')
						).join('');
					break;
				}
			}
			decoder.configure({ codec, optimizeForLatency: true });
		}
		decoder.decode(
			new EncodedVideoChunk({
				type: key ? 'key' : 'delta',
				timestamp: Math.round(performance.now() * 1000),
				data: msg.subarray(6),
			})
		);
		next = (seq + 1) >>> 0;
	}

	window.addEventListener('message', (event) => {
		if (
			event.source !== window ||
			event.origin !== location.origin ||
			!tracks.size
		)
			return;
		const frame = event.data?.voxlCameraFrame;
		if (typeof frame !== 'string') return;
		try {
			if (frame !== 'reset' && Date.now() - event.data.voxlReceived > 250)
				return recover();
			receive(frame);
		} catch {
			recover();
		}
	});

	function register(track) {
		const stop = track.stop.bind(track);
		const clone = track.clone.bind(track);
		const release = () => {
			if (tracks.delete(track) && !tracks.size) closeVideo();
		};
		Object.defineProperty(track, 'label', { value: label });
		track.getSettings = () => ({ ...settings });
		track.getCapabilities = capabilities;
		track.clone = () => register(clone());
		track.stop = () => {
			stop();
			release();
		};
		track.addEventListener('ended', release, { once: true });
		if (track.readyState === 'live') {
			tracks.add(track);
			if (tracks.size === 1) {
				reset();
				request('start');
			}
		}
		return track;
	}

	// An audio generator feeds Meet directly, without an output device,
	// microphone driver, playback on the speakers or AudioContext autoplay.
	const audioInfo = {
		deviceId: 'voxl-microphone-v1',
		groupId: 'voxl-audio',
		kind: 'audioinput',
		label: 'Voxl Microphone',
	};
	const rate = 48000;
	const samples = 960;
	const audioSettings = {
		deviceId: audioInfo.deviceId,
		groupId: audioInfo.groupId,
		channelCount: 1,
		sampleRate: rate,
		sampleSize: 16,
	};
	const audioCaps = () => ({
		deviceId: audioInfo.deviceId,
		groupId: audioInfo.groupId,
		channelCount: { min: 1, max: 1 },
		sampleRate: { min: rate, max: rate },
		sampleSize: { min: 16, max: 16 },
	});
	const canGenerate = !!window.MediaStreamTrackGenerator && !!window.AudioData;
	const mics = new Set();
	let generator;
	let writer;
	let timestamp = 0;
	let lastAudio = 0;
	let watchdog;
	function reconnectMic() {
		if (!writer) return;
		lastAudio = performance.now();
		window.postMessage({ voxlMicRequest: 'stop' }, location.origin);
		window.postMessage({ voxlMicRequest: 'start' }, location.origin);
	}

	function closeMic() {
		clearInterval(watchdog);
		window.postMessage({ voxlMicRequest: 'stop' }, location.origin);
		writer?.close().catch(() => {});
		generator?.stop();
		generator = undefined;
		writer = undefined;
	}

	function registerMic(track) {
		const stop = track.stop.bind(track);
		const clone = track.clone.bind(track);
		const release = () => {
			if (mics.delete(track) && !mics.size) closeMic();
		};
		Object.defineProperty(track, 'label', { value: audioInfo.label });
		track.getSettings = () => ({ ...audioSettings });
		track.getCapabilities = audioCaps;
		track.clone = () => registerMic(clone());
		track.stop = () => {
			stop();
			release();
		};
		track.addEventListener('ended', release, { once: true });
		if (track.readyState === 'live') mics.add(track);
		return track;
	}

	function microphone() {
		if (!generator) {
			generator = new MediaStreamTrackGenerator({ kind: 'audio' });
			writer = generator.writable.getWriter();
			timestamp = 0;
			lastAudio = performance.now();
			watchdog = setInterval(() => {
				if (performance.now() - lastAudio > 2500) reconnectMic();
			}, 1000);
			window.postMessage({ voxlMicRequest: 'start' }, location.origin);
		}
		return registerMic(generator.clone());
	}

	window.addEventListener('message', (event) => {
		if (!writer || event.source !== window || event.origin !== location.origin)
			return;
		const frame = event.data?.voxlMicFrame;
		if (typeof frame !== 'string' || frame.length !== (samples * 8) / 3) return;
		const at = event.data.voxlReceived;
		if (!Number.isFinite(at) || writer.desiredSize <= 0) return;
		const age = Math.max(0, Date.now() - at);
		if (age > 120) return;
		let bytes;
		try {
			bytes = decodeBytes(frame);
		} catch {
			return;
		}
		if (bytes.length !== samples * 2) return;
		// Anchor a restart to when the extension received the packet. After a
		// busy page recovers, several fresh frames can arrive in one turn.
		// Anchoring the oldest one to "now" would push the newest past the
		// lead limit. Keep a monotonic 20 ms cadence and the existing cap.
		const now = performance.now();
		const received = Math.round(Math.max(0, now - age) * 1000);
		if (!timestamp || now * 1000 - timestamp > 60000)
			timestamp = Math.max(timestamp, received);
		if (timestamp - now * 1000 > 60000) return;
		lastAudio = now;
		const audio = new AudioData({
			format: 's16',
			sampleRate: rate,
			numberOfFrames: samples,
			numberOfChannels: 1,
			timestamp,
			data: bytes,
		});
		timestamp += 20000;
		const active = writer;
		active
			.write(audio)
			.catch((error) => {
				if (writer !== active) return;
				console.warn('[voxl] microphone track failed', error);
				for (const track of mics) track.stop();
			})
			.finally(() => audio.close());
	});

	window.addEventListener('pagehide', () => {
		for (const track of tracks) track.stop();
		for (const track of mics) track.stop();
	});

	devices.enumerateDevices = async () => {
		const list = await enumerate();
		list.push({
			...info,
			toJSON: () => ({ ...info }),
			getCapabilities: capabilities,
		});
		if (canGenerate)
			list.push({
				...audioInfo,
				toJSON: () => ({ ...audioInfo }),
				getCapabilities: audioCaps,
			});
		return list;
	};

	function selects(input, id) {
		const constraint = input?.deviceId;
		const value = constraint?.exact ?? constraint?.ideal ?? constraint;
		return Array.isArray(value) ? value.includes(id) : value === id;
	}

	function cameraTrack() {
		if (canGenerateVideo) {
			if (!videoGen) {
				videoGen = new MediaStreamTrackGenerator({ kind: 'video' });
				videoWriter = videoGen.writable.getWriter();
				videoWriting = false;
			}
			return register(videoGen.clone());
		}
		ensureCanvas();
		return register(canvas.captureStream(frameRate).getVideoTracks()[0]);
	}

	devices.getUserMedia = async (constraints) => {
		const video = selects(constraints?.video, deviceId);
		const audio =
			canGenerate && selects(constraints?.audio, audioInfo.deviceId);
		if (!video && !audio) return capture(constraints);
		const native = { ...constraints };
		if (video) delete native.video;
		if (audio) delete native.audio;
		const stream =
			native.audio || native.video ? await capture(native) : new MediaStream();
		try {
			if (video) stream.addTrack(cameraTrack());
			if (audio) stream.addTrack(microphone());
			return stream;
		} catch (err) {
			stream.getTracks().forEach((t) => t.stop());
			throw err;
		}
	};
})();
