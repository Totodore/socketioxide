# socketioxide-core 0.21.1
* fix: the heartbeat loop of the remote adapters stopped for good after a heartbeat that could not be emitted, and the
other nodes then pruned the node. It now keeps running. `heartbeat_loop` returns `()` instead of a `Result`:
this is a breaking change shipped in a patch, only code that uses its result directly is affected [#849](https://github.com/Totodore/socketioxide/pull/849).
* feat: add `adapter::remote::stream::ReconnectStream` and `Backoff`, to get a new stream, with an exponential backoff,
each time the current one ends [#850](https://github.com/Totodore/socketioxide/pull/850).
* fix: a node now replies to an `InitHeartbeat` even if its origin is already known, so a node that lost the messages
of the cluster for a while discovers the live nodes again [#851](https://github.com/Totodore/socketioxide/pull/851).

# socketioxide-core 0.21.0
* refactor(*breaking*): the remote adapter modules `heartbeat`, `remote_packet`, `request` and `stream` moved from
`adapter` to `adapter::remote`. The new `adapter::remote::operations::RemoteOperations` trait provides the operations
forwarded to the other nodes of the cluster, and `adapter::remote::InitRes` the init future shared by the remote adapters [#824](https://github.com/Totodore/socketioxide/pull/824).
* fix: changing the rooms of a socket that left its namespace, by its id, created empty rooms that were never removed.
A socket targeted by its id that is not in the namespace is now ignored [#840](https://github.com/Totodore/socketioxide/pull/840).
* deps: bump `engineioxide-core` to 0.3

# socketioxide-core 0.20.0
* feat(*breaking*): add an `ack_timeout` field to `RequestOut` and `RequestIn` and a parameter to
`RemoteRequestHandler::recv_broadcast_with_ack`, to apply the ack timeout of the caller on the remote nodes [#822](https://github.com/Totodore/socketioxide/pull/822).
During a rolling upgrade, a node on a previous version rejects msgpack requests with a custom timeout.
* fix: a socket in several of the targeted rooms was selected several times when broadcasting [#813](https://github.com/Totodore/socketioxide/pull/813).

# socketioxide-core 0.19.1
* feat: add a new request module to share logic request handling logic between all adapters. 

# socketioxide-core 0.19.0
* feat(*breaking*): Add a new `ParseConfig` arg to parser `decode_{str/bin}` methods. 

# socketioxide-core 0.18.2
* feat: add new `Volatile` broadcast flag 

# socketioxide-core 0.18.1
* feat: add a `is_binary` method to `Packet` to check if the packet is binary.
* MSRV: rust-version is now 1.94

# socketioxide-core 0.18.0
* feat(*breaking*): expose global configured ack timeout to adapter implementations

# socketioxide-core 0.17.0
* feat(*breaking*): remote-adapter packets are now refactored in the core crate. Any adapter implementation can use
it through the `remote-adapter` flag.
* MSRV: rust-version is now 1.86 with edition 2024

# socketioxide-core 0.16.1
* deps: use engineioxide-core 0.1 rather than engineioxide

# socketioxide-core 0.16.0
* feat(*breaking*): remote adapters
