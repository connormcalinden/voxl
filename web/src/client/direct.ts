// The settings for the second connection, straight to the host over UDP (quic/session.ts).
// It is used without asking wherever the browser doesn't ask either. Where it would, that
// waits for a click here.
import type { Stats } from '../protocol';
import type { App } from './app';
import { el } from './app';
import { preference, remember } from './device';

export function createDirect(app: App) {
	const on = el<HTMLInputElement>('direct');
	const allow = el<HTMLButtonElement>('direct-allow');
	const hint = el('direct-hint');
	/** They may be tried without a click: they answered after one before. */
	let trusted = preference('direct-trusted') === '1';
	on.checked = preference('direct', '1') !== '0';

	function post(ask: boolean) {
		app.post({ t: 'direct', on: on.checked, trusted, ask });
	}
	post(false);
	on.addEventListener('change', () => {
		remember('direct', on.checked ? '1' : '0');
		post(false);
	});
	allow.addEventListener('click', () => {
		allow.disabled = true;
		// Long enough to answer the browser and for the attempt after that.
		setTimeout(() => (allow.disabled = false), 5000);
		post(true);
	});

	return {
		stats(m: Stats) {
			if (!m.direct || m.direct.trusted === trusted) return;
			trusted = m.direct.trusted;
			remember('direct-trusted', trusted ? '1' : '0');
		},
		draw(m?: Stats) {
			const row = el('transport-row');
			row.hidden = !m?.transport;
			if (m?.transport)
				el('transport').textContent =
					m.transport === 'quic'
						? 'QUIC · ' +
							(m.lossPct ?? 0).toFixed(1) +
							'% lost · ' +
							(m.recovered ?? 0) +
							' recovered'
						: 'WebSocket';
			el('direct-row').hidden = !m?.direct;
			const why =
				on.checked && m?.transport !== 'quic' ? m?.direct?.blocked : undefined;
			el('direct-ask').hidden = !why;
			allow.hidden = why !== 'ask';
			hint.textContent =
				why === 'denied'
					? 'Local network access is blocked in this site’s browser settings, so video stays on the WebSocket.'
					: 'On the same network as the host? Your browser will ask to let this page reach it directly.';
		},
	};
}
