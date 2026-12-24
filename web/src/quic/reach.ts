// Which of the host's addresses this page may try without the browser asking the user.
//
// Chromium guards the way from a page on the internet to an address on the local network
// with a question ("... wants to access devices on your local network"), for WebTransport
// since version 147. It asks at the first attempt, so a page mustn't make one until the user
// has asked for it. A page that came from a local address itself is free to, and a page's
// own host name is as local as the page. Firefox and Safari don't ask for WebTransport, but
// macOS and iOS may, in the name of the whole browser.

export interface Reach {
	hosts: string[];
	/** Why the host's own addresses are left out: the browser would ask, or the user has
	 * said no. */
	blocked?: 'ask' | 'denied';
}

/** Whether a page from this host can only have come from a local address. */
export function localHost(name: string): boolean {
	const host = name.replace(/^\[|\]$/g, '').toLowerCase();
	if (/(^|\.)(localhost|local)$/.test(host)) return true;
	if (host.includes(':'))
		return host === '::1' || /^(f[cd]|fe[89ab])/.test(host);
	const v4 = /^(\d+)\.(\d+)\.\d+\.\d+$/.exec(host);
	if (!v4) return false;
	const [a, b] = [+v4[1], +v4[2]];
	return (
		a === 10 ||
		a === 127 ||
		(a === 172 && b >> 4 === 1) ||
		(a === 192 && b === 168) ||
		(a === 169 && b === 254) ||
		(a === 100 && b >> 6 === 1)
	);
}

/** Whether the browser would ask, going by what it says now. */
export async function permission(): Promise<'granted' | 'prompt' | 'denied'> {
	try {
		// Not the older name, 'local-network-access': asking about that one crashed some
		// versions of Chrome.
		const { state } = await navigator.permissions.query({
			name: 'local-network' as PermissionName,
		});
		return state;
	} catch {
		// A browser without the question.
		return /Mac|iP(hone|ad|od)/.test(navigator.platform) ? 'prompt' : 'granted';
	}
}

/** `own`: the page's host. `may`: the user wants it even if the browser asks. */
export async function reachable(
	own: string,
	addrs: string[],
	may: boolean
): Promise<Reach> {
	const all = [own, ...addrs];
	if (localHost(own)) return { hosts: all };
	const state = await permission();
	if (state === 'denied') return { hosts: [own], blocked: 'denied' };
	if (state === 'granted' || may) return { hosts: all };
	return { hosts: [own], blocked: 'ask' };
}
