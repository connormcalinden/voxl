// Browser APIs voxl uses that TypeScript's DOM library doesn't include yet.

// Insertable streams for video (Chromium): write VideoFrames into a MediaStreamTrack.
interface MediaStreamTrackGenerator extends MediaStreamTrack {
	readonly writable: WritableStream<VideoFrame>;
}
declare var MediaStreamTrackGenerator: {
	prototype: MediaStreamTrackGenerator;
	new (init: { kind: 'video' | 'audio' }): MediaStreamTrackGenerator;
};

// Insertable streams for video (Chromium; Safari only in workers): read a camera track's
// VideoFrames.
declare var MediaStreamTrackProcessor: {
	new (init: { track: MediaStreamTrack }): {
		readonly readable: ReadableStream<VideoFrame>;
	};
};

// Keyboard Lock (Chromium): capture reserved shortcuts in fullscreen.
interface Keyboard {
	lock(keyCodes?: string[]): Promise<void>;
	unlock(): void;
}
interface Navigator {
	readonly keyboard?: Keyboard;
}

// Close requests (Chromium): Android's Back, or Esc.
interface CloseWatcher extends EventTarget {
	destroy(): void;
}
declare var CloseWatcher: {
	prototype: CloseWatcher;
	new (): CloseWatcher;
};

// Read by the bench tools (measure.mjs) and handy in the console.
interface Window {
	fps: number;
	voxlStats: unknown;
}
