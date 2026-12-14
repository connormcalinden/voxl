// Device preferences are local to this browser and origin. A preference is
// never permission to start sharing, including after a socket reconnect.
import { cmd } from '../protocol';
import type { App } from './app';
import { el } from './app';

export function preference(key: string, fallback = '') {
	try {
		return localStorage.getItem('voxl-' + key) ?? fallback;
	} catch {
		return fallback;
	}
}
export function remember(key: string, value: string) {
	try {
		localStorage.setItem('voxl-' + key, value);
	} catch {}
}

interface Capture {
	constraints(): MediaTrackConstraints;
	prepare(
		stream: MediaStream,
		current: () => boolean,
		test: boolean
	): Promise<void>;
	dispose(): void;
}

export function createDevice(app: App, id: 'cam' | 'mic', capture: Capture) {
	const camera = id === 'cam';
	const name = camera ? 'Camera' : 'Microphone';
	const kind = camera ? 'videoinput' : 'audioinput';
	const command = camera ? cmd.camera : cmd.mic;
	const btn = el<HTMLButtonElement>(id + '-btn');
	const select = el<HTMLSelectElement>(id + '-device');
	const test = el<HTMLButtonElement>(id + '-test');
	const share = el<HTMLButtonElement>(id + '-share');
	const status = el(id + '-state');
	const dialog = el<HTMLDialogElement>('settings');
	const preview = el<HTMLVideoElement>('cam-preview');
	let preferred = preference(kind);
	let stream: MediaStream | null = null;
	let available = false;
	let live = false;
	let testing = false;
	let pending = false;
	let generation = 0;
	let listGeneration = 0;
	let detail = '';
	let error = '';

	async function list() {
		if (!dialog.open || !available || !navigator.mediaDevices.enumerateDevices)
			return;
		const version = ++listGeneration;
		const devices = await navigator.mediaDevices
			.enumerateDevices()
			.catch(() => []);
		if (version !== listGeneration || !dialog.open || !available) return;
		const options = [new Option('System default', '')];
		for (const d of devices) {
			if (d.kind === kind && d.deviceId && d.deviceId !== 'default')
				options.push(
					new Option(d.label || name + ' ' + options.length, d.deviceId)
				);
		}
		// Never silently substitute a different camera or microphone.
		if (preferred && !options.some((o) => o.value === preferred))
			options.push(
				new Option(
					options.length > 1
						? 'Saved device unavailable'
						: 'Saved device · allow access to check',
					preferred
				)
			);
		select.replaceChildren(...options);
		select.value = preferred;
	}

	function render() {
		const busy = pending || live;
		btn.classList.toggle('on', live);
		btn.classList.toggle('err', !!error);
		btn.setAttribute('aria-pressed', String(live));
		btn.title =
			error ||
			(pending && !testing
				? 'Cancel'
				: 'Turn ' + name.toLowerCase() + (live ? ' off' : ' on')) +
				(live && detail ? ' · ' + detail : '');
		app.tools.classList.toggle(id + '-on', live || (pending && !testing));
		share.textContent = live
			? 'Stop sharing'
			: pending && !testing
				? 'Cancel'
				: 'Share';
		share.classList.toggle('active', live);
		test.textContent = testing ? 'Stop test' : 'Test locally';
		test.hidden = busy && !testing;
		select.disabled = test.disabled = share.disabled = !available;
		status.textContent = !available
			? app.readOnly
				? 'Read-only session'
				: !app.desk.w
					? 'Disconnected'
					: 'Unavailable on this host'
			: error ||
				(pending
					? 'Starting…'
					: testing
						? 'Local test only'
						: live
							? detail || 'Sharing'
							: 'Off');
		status.classList.toggle('error', !!error);
		if (camera) {
			const show = dialog.open && !!stream && (live || testing);
			preview.hidden = !show;
			const source = show ? stream : null;
			if (preview.srcObject !== source) preview.srcObject = source;
		}
	}

	function stop(message = '') {
		generation++;
		if (live) app.send(command(false));
		live = pending = testing = false;
		stream?.getTracks().forEach((t) => t.stop());
		stream = null;
		capture.dispose();
		detail = '';
		error = message;
		render();
	}

	async function start(local = false) {
		if (!available || !app.desk.w || app.readOnly) return;
		stop();
		const version = generation;
		const current = () => generation === version;
		testing = local;
		pending = true;
		render();
		try {
			const constraints = capture.constraints();
			if (preferred) constraints.deviceId = { exact: preferred };
			const media = await navigator.mediaDevices.getUserMedia(
				camera ? { video: constraints } : { audio: constraints }
			);
			if (!current()) {
				media.getTracks().forEach((t) => t.stop());
				return;
			}
			stream = media;
			const track = media.getTracks()[0];
			if (!track || track.readyState === 'ended') throw new Error();
			track.addEventListener('ended', () => {
				if (current()) stop(name + ' disconnected');
			});
			list();
			await capture.prepare(media, current, local);
			if (!current()) return;
			pending = false;
			if (!local) {
				live = true;
				app.send(command(true));
			}
			render();
		} catch (err) {
			if (!current()) return;
			console.warn('[voxl] ' + name, err);
			if (err instanceof Error && err.name === 'NotAllowedError')
				stop(name + ' access blocked');
			else if (
				preferred &&
				err instanceof Error &&
				(err.name === 'OverconstrainedError' || err.name === 'NotFoundError')
			)
				stop(
					'Saved ' +
						name.toLowerCase() +
						' unavailable. Choose another in Session settings.'
				);
			else if (err instanceof Error && err.name === 'NotSupportedError')
				stop(err.message);
			else stop(name + ' unavailable');
		}
	}

	function toggle() {
		if (live || (pending && !testing)) stop();
		else start();
	}
	function restart() {
		if (live || pending || testing) start(testing);
		else stop();
	}
	btn.addEventListener('click', () => {
		toggle();
		if (!app.tools.classList.contains('touch'))
			app.kbd.focus({ preventScroll: true });
	});
	share.addEventListener('click', toggle);
	test.addEventListener('click', () => (testing ? stop() : start(true)));
	select.addEventListener('change', () => {
		preferred = select.value;
		remember(kind, preferred);
		restart();
	});
	navigator.mediaDevices?.addEventListener('devicechange', list);
	dialog.addEventListener('close', () => {
		if (testing) stop();
		else render();
	});
	return {
		start,
		stop,
		restart,
		get live() {
			return live;
		},
		get available() {
			return available;
		},
		setup(enabled: boolean) {
			available = enabled && !!navigator.mediaDevices?.getUserMedia;
			app.tools.classList.toggle(id, available);
			if (!available) stop();
			else render();
			list();
		},
		open() {
			render();
			list();
		},
		describe(text: string) {
			if (text === detail) return;
			detail = text;
			render();
		},
	};
}
