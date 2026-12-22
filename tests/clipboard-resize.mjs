// The desktop's clipboard reaching the viewer, and two viewers of different sizes sharing
// one desktop. Linux, on a throwaway X server with RandR such as Xvfb; needs python-xlib.
// BROWSER_BIN=/path/to/chrome xvfb-run node tests/clipboard-resize.mjs ./target/debug/voxl
import './private-display.mjs';
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { once } from 'node:events';
import { setTimeout as sleep } from 'node:timers/promises';
import { chromium } from 'playwright-core';

const origin = 'http://127.0.0.1:16876';
const password = randomUUID();
const app = spawn(
	process.argv[2] || process.env.VOXL_BIN || './target/debug/voxl',
	[
		'--backend=x11',
		'--addr=127.0.0.1',
		'--port=16876',
		'--audio-enabled=false',
		'--enable-resize',
		'--framerate=10',
		'--file-transfers=none',
	],
	{
		env: { ...process.env, VOXL_PASSWORD: password },
		stdio: ['ignore', 'ignore', 'pipe'],
	}
);
/** Every size the desktop has had, from voxl's log. */
const sizes = [];
app.stderr.on('data', (d) => {
	for (const m of String(d).matchAll(/capturing (\d+x\d+) @/g))
		sizes.push(m[1]);
});

/** An app on the desktop that copies `text` and keeps it until the next copy. */
let owner;
async function desktopCopies(text) {
	const next = spawn(
		'python3',
		[
			'-c',
			`
import sys
from Xlib import X, Xatom, display
from Xlib.protocol import event
d = display.Display()
w = d.screen().root.create_window(0, 0, 1, 1, 0, X.CopyFromParent)
clip, targets, utf8 = (d.intern_atom(a) for a in ("CLIPBOARD", "TARGETS", "UTF8_STRING"))
w.set_selection_owner(clip, X.CurrentTime)
d.flush()
print("owned", flush=True)
while True:
    e = d.next_event()
    if e.type != X.SelectionRequest:
        continue
    if e.target == targets:
        e.requestor.change_property(e.property, Xatom.ATOM, 32, [targets, utf8])
    else:
        e.requestor.change_property(e.property, utf8, 8, sys.argv[1].encode())
    e.requestor.send_event(event.SelectionNotify(time=e.time, requestor=e.requestor,
        selection=e.selection, target=e.target, property=e.property))
    d.flush()
`,
			text,
		],
		{ stdio: ['ignore', 'pipe', 'inherit'] }
	);
	await once(next.stdout, 'data');
	owner?.kill();
	owner = next;
}

async function until(what, check) {
	const end = Date.now() + 8000;
	for (;;) {
		// oxlint-disable-next-line no-await-in-loop
		if (await check()) return;
		if (Date.now() > end)
			throw new Error(`timed out: ${what} (desktop sizes: ${sizes.join(' ')})`);
		// oxlint-disable-next-line no-await-in-loop
		await sleep(50);
	}
}

let browser;
try {
	await until('voxl to start', () =>
		fetch(origin + '/healthz').then(
			(r) => r.ok,
			() => false
		)
	);
	browser = await chromium.launch({
		executablePath: process.env.BROWSER_BIN,
		channel: 'chromium',
	});
	const context = await browser.newContext({
		httpCredentials: { username: 'test', password, origin },
		viewport: { width: 1000, height: 700 },
		permissions: ['clipboard-read', 'clipboard-write'],
	});
	const open = async (width, height) => {
		const page = await context.newPage();
		await page.setViewportSize({ width, height });
		await page.goto(origin + '/?scale=1');
		return page;
	};
	const first = await open(1000, 700);
	await until(
		'the first viewer to size the desktop',
		() => sizes.at(-1) === '1000x700'
	);

	const local = () => first.evaluate(() => navigator.clipboard.readText());
	await first.bringToFront();
	await desktopCopies('from the desktop');
	await until(
		'the first copy',
		async () => (await local()) === 'from the desktop'
	);
	// Something newer is copied on the viewer's computer, outside the viewer. The same
	// text copied again on the desktop must replace it.
	await first.evaluate(() => navigator.clipboard.writeText('copied locally'));
	await desktopCopies('from the desktop');
	await until(
		'the repeated copy',
		async () => (await local()) === 'from the desktop'
	);
	console.log('Repeated desktop copies reach the viewer');

	const second = await open(800, 600);
	const wanted = ['1000x700', '800x600'];
	await until('the second viewer to size the desktop', () =>
		sizes.includes('800x600')
	);
	// The viewer in use has the size it asks for, and the other one doesn't take it back.
	// Whose request comes last is a race, so resize it a few times.
	for (const width of [840, 880, 920, 960, 1040]) {
		// oxlint-disable-next-line no-await-in-loop
		await sleep(700);
		// oxlint-disable-next-line no-await-in-loop
		await second.setViewportSize({ width, height: 600 });
		wanted.push(`${width}x600`);
	}
	await sleep(1500);
	assert.deepEqual(sizes.slice(1), wanted, 'desktop sizes');
	console.log('Two viewers of different sizes settle');
	await second.close();
} finally {
	await browser?.close();
	owner?.kill();
	app.kill();
}
