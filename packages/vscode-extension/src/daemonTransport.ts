import { LinkRpcConnection } from "@hediet/linkrpc";
import { connectNdjson } from "@hediet/linkrpc/node";
import { createConnection } from "node:net";

export interface DaemonConnection {
	readonly connection: LinkRpcConnection<undefined>;
	readonly onClose: (listener: () => void) => { dispose(): void };
	close(): void;
}

/**
 * Dial the service's LinkRPC endpoint (`npipe://./pipe/name`, `unix:/path`, or a raw socket or
 * pipe path) and authenticate with the `hubrpc::initialize` handshake.
 */
export async function connectDaemon(
	endpoint: string,
	token: string,
	log?: (message: string) => void,
): Promise<DaemonConnection> {
	log?.(`Connecting to daemon transport ${endpoint}`);
	const socket = createConnection(socketPath(endpoint));
	const closeListeners = new Set<() => void>();
	let connection: LinkRpcConnection<undefined> | undefined;
	let closed = false;
	let rejectConnecting: ((error: Error) => void) | undefined;

	const close = (): void => {
		if (closed) {
			return;
		}
		closed = true;
		connection?.close();
		socket.destroy();
		log?.("Daemon transport closed");
		try {
			for (const listener of closeListeners) {
				listener();
			}
		} finally {
			closeListeners.clear();
		}
	};

	socket.on("error", (error) => {
		log?.(`Daemon transport error: ${error.message}`);
		rejectConnecting?.(error);
		close();
	});
	socket.on("close", close);

	try {
		await new Promise<void>((resolve, reject) => {
			rejectConnecting = reject;
			socket.once("connect", resolve);
			socket.once("close", () => reject(new Error("Daemon transport closed while connecting")));
		});
		rejectConnecting = undefined;
		log?.("Connected to daemon transport");

		const { transport } = await connectNdjson({
			input: socket,
			output: socket,
			onClose: close,
			initialize: { kind: "client", token },
			trace: (direction, message) => {
				// The handshake carries the token.
				if ("method" in message && initializeMethods.has(message.method)) {
					return;
				}
				log?.(`${direction === "send" ? "extension -> daemon" : "daemon -> extension"} ${JSON.stringify(message)}`);
			},
		});
		connection = LinkRpcConnection.fromTransport(transport);
		if (closed) {
			connection.close();
		}
	} catch (error) {
		rejectConnecting = undefined;
		close();
		throw error;
	}

	return {
		connection,
		onClose: (listener) => {
			if (closed) {
				queueMicrotask(listener);
				return { dispose: () => undefined };
			}
			closeListeners.add(listener);
			return { dispose: () => closeListeners.delete(listener) };
		},
		close,
	};
}

const initializeMethods = new Set(["hubrpc::initialize", "linkrpc::initialize"]);

/** The socket or pipe path of a local LinkRPC endpoint URI. */
export function socketPath(endpoint: string): string {
	const pipe = /^npipe:\/\/([^/]*)\/pipe\/(.+)$/i.exec(endpoint);
	if (pipe) {
		return `\\\\${pipe[1] || "."}\\pipe\\${pipe[2]}`;
	}
	if (/^unix:/i.test(endpoint)) {
		return endpoint.slice("unix:".length).replace(/^\/\/(?=\/)/, "");
	}
	if (/^[a-z][a-z0-9+.-]*:\/\//i.test(endpoint)) {
		throw new Error(`Unsupported dbgjs service endpoint ${endpoint}; expected npipe:// or unix:`);
	}
	return endpoint;
}