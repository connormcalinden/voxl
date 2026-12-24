// Wire protocol between the browser and the server (src/server.rs), and the messages
// the page and its worker exchange. The main socket can carry everything: binary messages
// start with a type byte, text messages are JSON from the server and short
// comma-separated commands from the client.

import type { DelayReport } from './timing';

/** Type byte of binary messages. */
export const Bin = {
	/** Server: H.264 stripe update (16-byte header, then Annex-B). */
	Video: 0x01,
	/** Server: Opus desktop audio. */
	Audio: 0x02,
	/** Server: cursor image (RGBA). */
	Cursor: 0x03,
	/** Server: clipboard image (PNG). */
	ClipImage: 0x04,
	/** Server: exact blocks to take back, all or runs of (first u32, count u16). */
	Clear: 0x06,
	/** Server: exact pixels of settled text (src/exact.rs has the layout), shown over the video. */
	Patch: 0x07,
	/** Server: copied text with formatting and pictures: lengths of text and HTML (u32), both, PNG. */
	ClipRich: 0x08,
	/** Intermediate parts of a clipboard message. Its own type ends the transfer. */
	ClipPart: 0x05,
	ClipPartUp: 0x15,
	/** Client: clipboard image (PNG). */
	ClipImageUp: 0x11,
	/** Client: microphone Opus packet. */
	MicOpus: 0x12,
	/** Client: microphone PCM (s16le mono 48 kHz). */
	MicPcm: 0x13,
	/** Client: camera frame: flags (bit 0 keyframe), sequence number (u32 BE), H.264 (Annex B). */
	Camera: 0x14,
	/** A fallback frame prefixed with a u32 monotonic timestamp and the original type. */
	TimedMedia: 0x16,
} as const;

/** Leading bytes reserved before media payloads for zero-copy timestamp/fallback framing. */
export const MEDIA_HEAD = 5;

/** A horizontal band of the screen encoded as its own H.264 stream: [y, height]. */
export type Stripe = [y: number, h: number];

export interface FilesConfig {
	drop?: boolean;
	upload: boolean;
	download: boolean;
	/** Folder (relative to the shared root) the panel opens and uploads into. */
	dir: string;
}

/** The desktop's camera (--camera-enabled): the picture size and rate it takes. */
export interface CameraConfig {
	/** Browser relay can change dimensions. Native devices have a fixed format. */
	flexible?: boolean;
	w: number;
	h: number;
	fps: number;
}

export interface Hello {
	t: 'hello';
	viewer?: string;
	clipChunks?: boolean;
	mediaUplinks?: boolean;
	w: number;
	h: number;
	/** The server's platform: 'linux' (X11) or 'macos'. */
	os?: string;
	audio: boolean;
	/** --framerate. Hosts that send it take `cmd.frameRate`. */
	maxFrameRate?: number;
	mic?: boolean;
	camera?: CameraConfig;
	stripes?: Stripe[];
	files?: FilesConfig;
	/** The server only shows the desktop: the viewer cannot send input. */
	readOnly?: boolean;
	/** Dynamic resolution: desktop pixels per CSS pixel of the viewer's window. */
	resize?: { scale: number };
	/** macOS: one shared display, selected by its CoreGraphics ID. */
	displays?: {
		selected: number;
		available: { id: number; name: string }[];
		/** The host can add a display that matches this viewer's window. */
		virtual?: { on: boolean };
	};
}

/** JSON text messages from the server. */
export type ServerMessage =
	| Hello
	| {
			t: 'ping';
			s: number;
			rtt?: number;
			micUsed?: boolean | null;
			/** The encoder in use now, for display. Older hosts don't say. */
			encoder?: string | null;
			/** The last video message sent over QUIC, while video goes that way. */
			quic?: number | null;
	  }
	/** A second connection for video and audio, over UDP (src/quic). */
	| { t: 'quic'; port: number; hashes: string[]; addrs: string[]; key: string }
	/** Video goes that way from its message `seq` on. */
	| { t: 'quicEpoch'; seq: number }
	| { t: 'clip'; d: string }
	/** Another viewer put something else on the desktop's clipboard. */
	| { t: 'clipTaken' }
	| { t: 'mic'; on: boolean }
	/** The display that matches this window couldn't be made or resized. */
	| { t: 'vdisp'; error: string }
	| { t: 'voice' | 'webcam'; key: string }
	/** This viewer holds the camera (or no longer does); `want`: an app is reading it. */
	| { t: 'cam'; on: boolean; want?: boolean }
	/** Send a camera keyframe next. */
	| { t: 'camkf' }
	| { t: 'close' };

/** Text commands to the server. */
export const cmd = {
	ack: (frame: number) => `a,${frame}`,
	/** A frame has arrived whole; `ack` follows once it's decoded. */
	received: (frame: number) => `g,${frame}`,
	move: (x: number, y: number) => `m,${x},${y}`,
	button: (button: number, down: boolean) => `b,${button},${down ? 1 : 0}`,
	/** Scroll in desktop pixels; the server turns it into smooth scrolling or wheel clicks. */
	scroll: (dx: number, dy: number) => `sp,${dx.toFixed(1)},${dy.toFixed(1)}`,
	key: (keysym: number, down: boolean) => `k,${keysym},${down ? 1 : 0}`,
	releaseAll: 'r',
	clipboard: (text: string) => `c,${text}`,
	video: (on: boolean) => `v,${on ? 1 : 0}`,
	/** The most frames per second this viewer can use, up to the host's --framerate. */
	frameRate: (fps: number) => `fr,${fps}`,
	audio: (on: boolean) => `au,${on ? 1 : 0}`,
	mic: (on: boolean) => `mi,${on ? 1 : 0}`,
	camera: (on: boolean) => `ca,${on ? 1 : 0}`,
	/** Ask for a desktop of this size (dynamic resolution). */
	resize: (w: number, h: number) => `sz,${w},${h}`,
	display: (id: number) => `ds,${id}`,
	/** Make (or resize) an extra display of this many points for this window. */
	virtualDisplay: (w: number, h: number, hidpi: boolean) =>
		`vd,1,${w},${h},${hidpi ? 1 : 0}`,
	leaveVirtual: 'vd,0',
	/** This viewer shows exact patches. */
	exact: 'px,1',
	keyframe: 'kf',
	clipChunks: 'cc',
	/** This viewer takes `Bin.ClipRich`. */
	clipRich: 'rc',
	renewVoice: 'vr',
	renewCamera: 'cr',
	pong: (sent: number) => `po,${sent}`,
} as const;

/** Header of a video message (after the type byte). */
export interface VideoHeader {
	key: boolean;
	frame: number;
	/** Server-side pipeline time (capture to send), in 0.1 ms. */
	pipe: number;
	stripe: number;
	/** Stripe updates that make up this frame. */
	parts: number;
}

export function parseVideoHeader(b: Uint8Array): VideoHeader {
	const u32 = (i: number) =>
		((b[i] << 24) | (b[i + 1] << 16) | (b[i + 2] << 8) | b[i + 3]) >>> 0;
	return {
		key: (b[1] & 1) === 1,
		frame: u32(2),
		pipe: u32(6),
		stripe: b[10],
		parts: b[12],
	};
}
export const VIDEO_HEADER_BYTES = 16;

// ---- page <-> worker ----

export interface StripeFrame {
	/** The frame it is part of. */
	id: number;
	i: number;
	y: number;
	frame: VideoFrame;
}

export interface Stats {
	t: 'stats';
	rtt: number | null;
	micUsed: boolean | null;
	encoder: string | null;
	voiceReady: boolean;
	voiceRtt: number | null;
	voiceDropped: number;
	cameraReady: boolean;
	cameraPaused: boolean;
	cameraRate: number;
	cameraDropped: number;
	fps: number;
	kbps: number;
	decodeMs: number;
	pipeMs: number;
	/** Where the delay comes from; left out with too few recent frames to say. */
	delay?: DelayReport;
	codec: string | null;
	stripes: number;
	dropped: number;
	queue: number;
	/** What video comes by. */
	transport?: 'websocket' | 'quic';
	/** Datagrams lost on the way in the last second, before any were made up for. */
	lossPct?: number;
	/** Datagrams worked out from the others since this connection was made. */
	recovered?: number;
	/** The direct connection, if this browser can: why the host's own addresses aren't
	 * tried, and whether they answered after the user allowed them. */
	direct?: { blocked?: 'ask' | 'denied'; trusted: boolean };
}

/** Worker -> page. Server messages other than ping and close are forwarded as is. */
export type FromWorker =
	| { t: 'cameraRate'; factor: number }
	| { t: 'status'; s: 'open' | 'closed' }
	| { t: 'cursor'; buf: ArrayBuffer }
	| { t: 'clipImage' | 'clipRich'; buf: ArrayBuffer }
	| { t: 'log'; s: string }
	/** The worker draws on the canvas from now on instead of writing to the tracks. */
	| { t: 'canvas' }
	| Stats
	| Exclude<
			ServerMessage,
			{ t: 'ping' } | { t: 'close' } | { t: 'quic' } | { t: 'quicEpoch' }
	  >;

/** Page -> worker. */
export type ToWorker =
	| {
			t: 'init';
			canvas: OffscreenCanvas;
			exact: OffscreenCanvas;
			url: string;
			presentToMain: boolean;
	  }
	/** Where to write each stripe's frames: the tracks of the <video>s built for the
	 * `hello`th hello. None if this browser can't transfer them. */
	| { t: 'tracks'; hello: number; tracks: WritableStream<VideoFrame>[] }
	| { t: 'retry' }
	/** Whether to use QUIC. `trusted`: the host's own addresses are fine to try. `ask`: try
	 * them now, even if the browser asks the user about it. */
	| { t: 'direct'; on: boolean; trusted: boolean; ask: boolean }
	| { t: 'send'; d: string }
	| { t: 'sendBin'; d: ArrayBuffer; at?: number; head?: number }
	| { t: 'video'; on: boolean }
	| { t: 'audioPort'; port: MessagePort };

/** Worker -> desktop audio worklet: one decoded chunk, planar. */
export interface PcmChunk {
	l: Float32Array;
	r: Float32Array;
}
