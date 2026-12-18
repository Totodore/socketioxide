# socketioxide-postgres 0.4.0
* fix: the adapter never listened again once the notification stream was lost, for example when PostgreSQL restarted.
It now listens again with an exponential backoff [#850](https://github.com/Totodore/socketioxide/pull/850).
* fix: after listening again, the adapter emits a new initial heartbeat to discover the other nodes. Until then,
`broadcast_with_ack`, `fetch_sockets` and `rooms` silently returned local results only [#851](https://github.com/Totodore/socketioxide/pull/851), closes [#833](https://github.com/Totodore/socketioxide/issues/833).
* fix(*breaking*): the stream returned by `Driver::listen` must now end when the subscription is lost, and the driver
must not subscribe again by itself behind it. Only custom drivers are affected [#850](https://github.com/Totodore/socketioxide/pull/850).
* deps: bump `socketioxide-core` to 0.21.1

# socketioxide-postgres 0.3.0
* refactor: the operations forwarded to the other nodes come from the `RemoteOperations` trait of `socketioxide-core`.
`InitRes` is now an alias of `socketioxide_core::adapter::remote::InitRes` [#824](https://github.com/Totodore/socketioxide/pull/824).
* deps(*breaking*): bump `socketioxide-core` to 0.21. This version only works with `socketioxide` 0.19.

# socketioxide-postgres 0.2.0
* fix(*breaking*): `Driver::close` now takes the channels to stop listening to. With the tokio-postgres driver,
deleting a namespace stopped the notifications of every namespace of the node (`UNLISTEN *`) [#806](https://github.com/Totodore/socketioxide/pull/806).
* fix: leak of a response handler when `broadcast_with_ack` failed or was cancelled [#802](https://github.com/Totodore/socketioxide/pull/802).
* fix: apply the ack timeout of the caller on the remote nodes [#822](https://github.com/Totodore/socketioxide/pull/822).
* deps: bump `socketioxide-core` to 0.20
* deps: `sqlx` depends on a `ctutils` version affected by RUSTSEC-2026-0385.
Run `cargo update -p ctutils` to get the fixed version [#814](https://github.com/Totodore/socketioxide/pull/814).

# socketioxide-postgres 0.1.2
* fix: leak of response handler entries for rooms and fetch_sockets requests

# socketioxide-postgres 0.1.1
* deps: bump `socketioxide-core` to 0.19

# socketioxide-postgres 0.1.0
* Initial release!
