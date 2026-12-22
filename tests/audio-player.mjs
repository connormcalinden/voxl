// The desktop audio worklet on a simulated clock: numbered samples say how late it plays.
import assert from 'node:assert/strict';
import { runInNewContext } from 'node:vm';
import { execFileSync } from 'node:child_process';

const bundle = execFileSync(
	process.env.ESBUILD || 'esbuild',
	['web/src/worklets/audio.ts', '--bundle', '--target=es2022'],
	{ encoding: 'utf8' }
);

/** How late (ms) audio plays at each of the times `at`. */
function late(at, { drift = 0, delay = () => 0.002, still = () => false }) {
	let Player;
	let wall = 0;
	const scope = {
		currentTime: 0,
		sampleRate: 48000,
		Date: { now: () => wall },
		registerProcessor: (_, c) => (Player = c),
		AudioWorkletProcessor: class {
			port = { addEventListener() {}, start() {} };
		},
	};
	runInNewContext(bundle, scope);
	const player = new Player();
	const hz = 48000 * (1 + drift);
	const queue = [];
	const found = [];
	let made = 0;
	const out = [new Float32Array(128), new Float32Array(128)];
	for (let i = 0; found.length < at.length; i++) {
		const t = (i * 128) / 48000;
		wall = 1e12 + t * 1000;
		for (; made / hz <= t; made += 480) {
			const l = Float32Array.from({ length: 480 }, (_, k) => made + k + 1);
			queue.push([made / hz + delay(made / hz), l]);
		}
		while (queue.length && queue[0][0] <= t) {
			const [, l] = queue.shift();
			player.push({ l, r: l });
		}
		if (still(t)) continue;
		scope.currentTime += 128 / 48000;
		for (const o of out) o.fill(0);
		player.process([], [out]);
		assert.ok(out[0].every(Number.isFinite));
		if (t >= at[found.length] && out[0][64])
			found.push(Math.round((t - out[0][64] / hz) * 1000));
	}
	return found;
}
const under = (ms, list, what) =>
	assert.ok(
		list.every((x) => x < ms),
		`${what}: ${list} ms late`
	);

for (const drift of [2e-4, -2e-4])
	under(30, late([10, 100, 300], { drift }), 'clocks apart');
under(30, late([10.5, 30], { still: (t) => t < 10 }), 'autoplay held back');
for (const s of [0.2, 0.3, 2])
	under(
		30,
		late([20 + s + 0.5, 40, 60], { still: (t) => t > 20 && t < 20 + s }),
		`output stopped for ${s} s`
	);
const gap = (t) => (t > 20 && t < 20.06 ? 20.06 - t : 0.002);
assert.ok(late([40], { delay: gap })[0] < 30, 'one gap is forgotten');
/** Clicks of `ms` every `every` seconds, with the host's second of silence after each: how
 * many are heard in half a minute, and how late the last is (ms). */
function clicks(ms, every) {
	let Player;
	let wall = 0;
	const scope = {
		currentTime: 0,
		sampleRate: 48000,
		Date: { now: () => wall },
		registerProcessor: (_, c) => (Player = c),
		AudioWorkletProcessor: class {
			port = { addEventListener() {}, start() {} };
		},
	};
	runInNewContext(bundle, scope);
	const player = new Player();
	const out = [new Float32Array(128), new Float32Array(128)];
	const heard = [];
	let packet = 0;
	for (; scope.currentTime < 30; scope.currentTime += 128 / 48000) {
		wall = 1e12 + scope.currentTime * 1000;
		for (; packet * 0.01 + 0.012 <= scope.currentTime; packet++) {
			const since = packet % Math.round(every * 100);
			if (since > 100) continue;
			const l = Float32Array.from({ length: 480 }, (_, k) =>
				!since && k < ms * 48 ? 0.5 : 0
			);
			player.push({ l, r: l });
		}
		for (const o of out) o.fill(0);
		player.process([], [out]);
		if (out[0].some((x) => x > 0.1)) {
			const n = Math.round(scope.currentTime / every - 0.02);
			heard[n] ??= Math.round((scope.currentTime - n * every) * 1000);
		}
	}
	return [heard.filter((x) => x !== undefined).length, heard.at(-1)];
}
for (const [ms, every] of [
	[3, 1.5],
	[10, 1.1],
	[3, 5],
]) {
	const [heard, last] = clicks(ms, every);
	const made = Math.floor(30 / every);
	assert.ok(heard >= made - 1, `clicks of ${ms} ms: ${heard} of ${made} heard`);
	assert.ok(last < 60, `clicks of ${ms} ms every ${every} s: ${last} ms late`);
}
console.log('Clock drift, held-back autoplay, device changes and gaps passed');
