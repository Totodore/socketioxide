# socketioxide-mongodb 0.3.0
* fix: the adapter never watched the collection again once the change stream was lost, for example after an outage longer
than the server selection timeout. It now watches it again with an exponential backoff [#850](https://github.com/Totodore/socketioxide/pull/850).
* fix: after watching again, the adapter emits a new initial heartbeat to discover the other nodes. Until then,
`broadcast_with_ack`, `fetch_sockets` and `rooms` silently returned local results only [#851](https://github.com/Totodore/socketioxide/pull/851), closes [#833](https://github.com/Totodore/socketioxide/issues/833).
* fix(*breaking*): `Driver::EvStream` now yields `Item` instead of `Result<Item, Self::Error>`. The stream must end
when events are lost, and an event that cannot be decoded should be skipped. Only custom drivers are affected [#850](https://github.com/Totodore/socketioxide/pull/850).
* deps: bump `socketioxide-core` to 0.21.1

# socketioxide-mongodb 0.2.0
* refactor: the operations forwarded to the other nodes come from the `RemoteOperations` trait of `socketioxide-core`.
`InitRes` is now an alias of `socketioxide_core::adapter::remote::InitRes` [#824](https://github.com/Totodore/socketioxide/pull/824).
* deps(*breaking*): bump `socketioxide-core` to 0.21. This version only works with `socketioxide` 0.19.

# socketioxide-mongodb 0.1.5
* fix: `close` was a no-op: a deleted namespace kept its change stream and its heartbeats running [#803](https://github.com/Totodore/socketioxide/pull/803).
* fix: leak of a response handler when `broadcast_with_ack` failed or was cancelled [#802](https://github.com/Totodore/socketioxide/pull/802).
* fix: apply the ack timeout of the caller on the remote nodes [#822](https://github.com/Totodore/socketioxide/pull/822).
* deps: bump `socketioxide-core` to 0.20
* deps: `mongodb` depends on `rustls-webpki` and `webpki-roots` versions affected by RUSTSEC-2026-0382 and RUSTSEC-2026-0381.
Run `cargo update -p rustls-webpki -p webpki-roots` to get the fixed versions [#800](https://github.com/Totodore/socketioxide/pull/800).

# socketioxide-mongodb 0.1.4
* deps: bump `socketioxide-core` to 0.19

# socketioxide-mongodb 0.1.3
* fix: rustdoc failed build

# socketioxide-mongodb 0.1.2
* fix: race condition between ack timeout and adapter request timeout when broadcasting with acks.

# socketioxide-mongodb 0.1.1
* fix: compilation error without default features.
* chore(deps): bump bson to 3.0.0

# socketioxide-mongodb 0.1.0
* Initial release!
