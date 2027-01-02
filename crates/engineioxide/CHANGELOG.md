# engineioxide 0.18.2
* fix: a polling request racing the start or the end of a websocket upgrade closed the session with
`MultipleHttpPollingError`. It is now answered with a noop packet, and a polling request handled right at the end of
an upgrade can no longer take packets meant for the websocket [#862](https://github.com/Totodore/socketioxide/pull/862), closes [#854](https://github.com/Totodore/socketioxide/issues/854).
* fix: a connection opened directly in websocket whose open packet could not be sent, for example because the client
had already reset it, left its session open for good and its disconnect handler was never called. The session is now
closed with `DisconnectReason::TransportError` [#858](https://github.com/Totodore/socketioxide/pull/858).

# engineioxide 0.18.1
* 0.18.0 was published without the changes of [#843](https://github.com/Totodore/socketioxide/pull/843) and is yanked. Upgrade from 0.17 directly to 0.18.1.
* feat(*breaking*): add a `DisconnectReason::ForcedClose` variant, for a connection forcefully closed by the server [#843](https://github.com/Totodore/socketioxide/pull/843).

# engineioxide 0.18.0 (yanked)
* chore(*breaking*): remove the `tracing` feature. `tracing` is now a regular dependency and logs are always emitted.
Remove `"tracing"` from the features of `engineioxide` in your `Cargo.toml` [#842](https://github.com/Totodore/socketioxide/pull/842).
* fix: a failed websocket upgrade closed the session of the client. Its polling transport is now kept [#808](https://github.com/Totodore/socketioxide/pull/808).
* fix: a websocket client that stopped reading its connection could block the end of its session
 [#805](https://github.com/Totodore/socketioxide/pull/805).
* deps: bump `engineioxide-core` to 0.3

# engineioxide 0.17.9
* fix(security): bump `engineioxide-core` to 0.2.3, fixing a remote panic when parsing multibyte or truncated packets [#794](https://github.com/Totodore/socketioxide/pull/794).
* fix: the websocket writer panicked if a polling request still held the socket lock at the end of an upgrade [#809](https://github.com/Totodore/socketioxide/pull/809).
* fix: a malformed `sid` opened a new session. It now returns the `Session ID unknown` error of the protocol [#815](https://github.com/Totodore/socketioxide/pull/815).
* fix: a request whose path only shares a prefix with `req_path` (e.g. `/engine.io-admin`) was captured by the
service. It now goes to the inner service [#816](https://github.com/Totodore/socketioxide/pull/816).
* fix: an extra pong received before the heartbeat job consumed the previous one was reported as a heartbeat
timeout [#817](https://github.com/Totodore/socketioxide/pull/817).

# engineioxide 0.17.8
* feat: `EngineIoService` now implements the `tower`/`hyper` `Service` traits for `(stream, request)` pairs,
to create a websocket connection from an already upgraded IO stream [#786](https://github.com/Totodore/socketioxide/pull/786).

# engineioxide 0.17.7
* feat(security): add `ws_max_message_size`/`ws_max_frame_size` config options to bound the size of incoming
websocket messages and frames, preventing memory exhaustion by malicious clients. Defaults to 64 MiB/16 MiB.
See [Github Advisory](https://github.com/Totodore/socketioxide/security/advisories/GHSA-55mf-67qm-4wpg).

# engineioxide 0.17.6
* feat: add `emit_{binary,many}_volatile` methods to `Socket` to emit volatile packets.

# engineioxide 0.17.5
fix: v3 packet header in polling payload should have a size in utf-16 code points.

# engineioxide 0.17.4
* MSRV: rust-version is now 1.94
* fix: issue [#731](https://github.com/Totodore/socketioxide/issues/731). Memory leak with unclaimed engine.io sessions whose WebSocket upgrade is started but never completed.
* fix: missing packet separator when polling a parked v4 encoder.
* fix: incorrectly merged binary/string packets when polling a parked v3 encoder.
* fix: v3 encoded payload size is never re-computed for max payload size threshold.
* fix: v3 decoder infinite loop with malformed packet
* fix: base64 binary packet protocol mismatch with payload starting with `4`.
* fix: fix potential panic in debug with malicious v3 packets.
* fix: expect b64 query param to be equal to 1 or true to enable b64 encoding.

# engineioxide 0.17.3
* fix: issue [#719](https://github.com/Totodore/socketioxide/issues/719). Because of an unpinned dependency on `tokio-util`
building engineioxide would fail with `tokio-util < 0.7.14`.

# engineioxide 0.17.2
* fix: `Noop` packet was emitted only one time during the upgrade mechanism, leading to an infinite upgrade loop when the client sent multiple http polling requests.
* fix: the socket closing process was incorrect in some edge cases, leading to leaky sockets. This fix ensures that sockets are properly closed and resources are released.
* feat: improve traces in the upgrade and closing mechanisms.

# engineioxide 0.17.1
* fix: upgrade process was timing out when the client made accidentally more
than one polling requests while upgrading (#497).

# engineioxide 0.17
* MSRV: rust-version is now 1.86 with edition 2024

# engineioxide 0.16.2
* fix: pause heartbeat when the socket is being upgraded to avoid the client
from resending polling requests to respond to ping packets.
* deps: use engineioxide-core 0.1 as a dependency

# engineioxide 0.16.1
* feat: add `Config::ws_read_buffer_size` to set the read buffer size for each websocket.
It will default to 4KiB (previously 128KiB). You can increase it if you have high message throughput and less sockets.

# engineioxide 0.16.0
* deps: bump `thiserror` to 2.0
* deps: bump `tokio-tungstenite` to 0.26
* docs: fix grammar/typos
* fix(engineio): heartbeat start delay
