// Imported first by tests that start voxl on an X display: they draw on it, resize it, type
// and use its clipboard, so they must not run on the desktop someone is using.
import { spawnSync } from 'node:child_process';

const check = spawnSync(
	'python3',
	[
		'-c',
		`
from Xlib import X, display
d = display.Display()
wm = d.screen().root.get_full_property(d.intern_atom('_NET_SUPPORTING_WM_CHECK'), X.AnyPropertyType)
raise SystemExit(3 if wm or d.query_extension('XWAYLAND') else 0)
`,
	],
	{ encoding: 'utf8' }
);
if (check.status !== 0) {
	console.error(
		check.status === 3
			? `DISPLAY=${process.env.DISPLAY} is a real desktop: run this under xvfb-run`
			: `no X display to test on (needs python-xlib):\n${check.stderr}`
	);
	process.exit(1);
}

/** Waits for a host started just now: opening a GPU's encoder takes a moment. */
export async function listening(origin) {
	for (let i = 0; i < 100; i++) {
		// oxlint-disable-next-line no-await-in-loop
		if (await fetch(origin + '/healthz').catch(() => null)) return;
		// oxlint-disable-next-line no-await-in-loop
		await new Promise((done) => setTimeout(done, 50));
	}
	throw new Error('voxl is not listening on ' + origin);
}
