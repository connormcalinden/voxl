import type { Hello, Stats } from '../protocol';
import type { App } from './app';
import { el } from './app';
import { preference, remember } from './device';
import type { createDevice } from './device';
import { createMachines } from './machines';
import { createDirect } from './direct';

type Device = ReturnType<typeof createDevice>;

export function createSettings(
	app: App,
	cam: Device,
	mic: Device,
	release: () => void
) {
	const panel = el<HTMLDialogElement>('settings');
	const trigger = el('settings-btn');
	const pin = el<HTMLInputElement>('pin-stats');
	const overlay = el('stats');
	const connection = el('connection');
	const retry = el('retry');
	const restore = el('restore');
	const upgrade = el('upgrade');
	const version = document.querySelector<HTMLMetaElement>(
		'meta[name="voxl-viewer"]'
	)?.content;
	const history = document.getElementById('history')!;
	const machines = createMachines(app);
	const samples: number[] = [];
	let resumeCamera = false;
	let resumeMic = false;
	let ignored: string | undefined;
	let latest: Stats | undefined;
	let wasConnected = false;

	pin.checked =
		new URLSearchParams(location.search).has('stats') ||
		preference('pin-stats') === '1';
	pin.addEventListener('change', () => {
		remember('pin-stats', pin.checked ? '1' : '0');
		draw();
	});
	const direct = createDirect(app);
	trigger.addEventListener('click', () => {
		release();
		panel.showModal();
		cam.open();
		mic.open();
		machines.open();
		draw();
	});
	panel.addEventListener('keydown', (e) => e.stopPropagation());
	panel.addEventListener('click', (e) => {
		if (e.target !== panel) return;
		const r = panel.getBoundingClientRect();
		if (
			e.clientX < r.left ||
			e.clientX > r.right ||
			e.clientY < r.top ||
			e.clientY > r.bottom
		)
			panel.close();
	});
	panel.addEventListener('close', () => {
		if (!app.tools.classList.contains('touch'))
			app.kbd.focus({ preventScroll: true });
	});
	el('settings-close').addEventListener('click', () => panel.close());
	el('release-input').addEventListener('click', () => {
		release();
		panel.close();
	});
	retry.addEventListener('click', () => app.post({ t: 'retry' }));
	window.addEventListener('online', () => app.post({ t: 'retry' }));
	el('refresh').addEventListener('click', () => location.reload());
	el('later').addEventListener('click', () => {
		ignored = upgrade.dataset.version;
		upgrade.hidden = true;
	});
	el('session-notices').addEventListener('click', (e) => {
		if (
			e.target instanceof HTMLButtonElement &&
			!app.tools.classList.contains('touch')
		)
			app.kbd.focus({ preventScroll: true });
	});
	function dismiss() {
		resumeCamera = resumeMic = false;
		restore.hidden = true;
	}
	el('dismiss').addEventListener('click', dismiss);
	el('resume').addEventListener('click', () => {
		if (resumeCamera && !cam.live) cam.start();
		if (resumeMic && !mic.live) mic.start();
		dismiss();
	});
	// Individual controls supersede an outstanding offer to resume.
	for (const id of [
		'cam-btn',
		'mic-btn',
		'cam-share',
		'mic-share',
		'cam-test',
		'mic-test',
	])
		el(id).addEventListener('click', dismiss);

	function draw() {
		const m = latest;
		overlay.style.display = pin.checked && m ? 'block' : 'none';
		if (!panel.open && !pin.checked) return;
		const rtt = m?.rtt ? m.rtt + ' ms' : '—';
		const fps = m ? m.fps.toFixed(1) + ' fps' : '—';
		const rate = m ? (m.kbps / 1000).toFixed(2) + ' Mbps' : '—';
		const decode = m?.fps ? m.decodeMs.toFixed(1) + ' ms' : '—';
		const pipeline = m?.fps ? m.pipeMs.toFixed(1) + ' ms' : '—';
		if (pin.checked && m)
			overlay.textContent =
				fps +
				'  ' +
				rate +
				'  RTT ' +
				rtt +
				'\ndecode ' +
				decode +
				'  server ' +
				pipeline +
				'\n' +
				(m.codec || '') +
				' q=' +
				m.queue +
				' dropped=' +
				m.dropped;
		if (!panel.open) return;
		el('rtt').textContent = rtt;
		el('fps').textContent = fps;
		el('bitrate').textContent = rate;
		el('resolution').textContent = app.desk.w
			? app.desk.w + ' × ' + app.desk.h
			: '—';
		el('decode').textContent = decode;
		el('pipeline').textContent = pipeline;
		el('dropped').textContent = m ? String(m.dropped) : '—';
		el('encoder').textContent = m?.encoder ?? '';
		el('encoder-row').hidden = !m?.encoder;
		direct.draw(m);
		const max = Math.max(50, ...samples);
		history.setAttribute(
			'points',
			samples
				.map(
					(v, i) =>
						180 -
						((samples.length - 1 - i) * 180) / 29 +
						',' +
						(35 - (34 * v) / max)
				)
				.join(' ')
		);
	}
	function connected(m: Hello) {
		if (!wasConnected && (resumeCamera || resumeMic)) {
			resumeCamera &&= cam.available;
			resumeMic &&= mic.available;
			restore.hidden = !(resumeCamera || resumeMic);
			el('restore-label').textContent =
				'Reconnected. ' +
				(resumeCamera && resumeMic
					? 'Camera and mic'
					: resumeCamera
						? 'Camera'
						: 'Mic') +
				' off.';
		}
		wasConnected = true;
		upgrade.hidden =
			!m.viewer || !version || version === m.viewer || m.viewer === ignored;
		upgrade.dataset.version = m.viewer;
		retry.hidden = true;
		el('release-input').hidden = app.readOnly;
		machines.connected();
		connection.textContent = 'Connected';
		connection.classList.add('connected');
		draw();
	}
	function disconnected() {
		if (wasConnected) {
			resumeCamera ||= cam.live;
			resumeMic ||= mic.live;
		}
		wasConnected = false;
		restore.hidden = upgrade.hidden = true;
		connection.classList.remove('connected');
		connection.textContent = 'Reconnecting';
		retry.hidden = false;
		el('release-input').hidden = true;
		machines.disconnected();
		latest = undefined;
		el('uplink').hidden = true;
		samples.length = 0;
		draw();
	}
	function stats(m: Stats) {
		if (!wasConnected) return;
		latest = m;
		direct.stats(m);
		const info = el('uplink');
		info.hidden = !(mic.live || cam.live);
		info.textContent = [
			mic.live
				? (m.voiceReady
						? 'Voice · ' + (m.voiceRtt ?? '…') + ' ms RTT'
						: 'Voice · shared connection') +
					' · ' +
					m.voiceDropped +
					' skipped'
				: null,
			cam.live
				? 'Camera · ' +
					(m.cameraPaused
						? 'paused for microphone'
						: m.cameraReady
							? 'dedicated'
							: 'shared connection') +
					' · ' +
					Math.round(m.cameraRate * 100) +
					'% bitrate · ' +
					m.cameraDropped +
					' skipped'
				: null,
		]
			.filter(Boolean)
			.join(' / ');
		if (mic.live && m.micUsed != null)
			mic.describe(
				m.micUsed ? 'In use by an app' : 'Sharing · no app using it'
			);
		if (m.rtt) {
			samples.push(m.rtt);
			if (samples.length > 30) samples.shift();
		}
		draw();
	}
	return { connected, disconnected, stats };
}
