# socketioxide-parser-common 0.18.0
* deps(*breaking*): bump `socketioxide-core` to 0.21

# socketioxide-parser-common 0.17.3
* fix: a string packet received during a binary packet was processed normally and the next binary frames completed
the stale packet. It is now rejected, which closes the connection [#811](https://github.com/Totodore/socketioxide/pull/811).
* deps: bump `socketioxide-core` to 0.20

# socketioxide-parser-common 0.17.2
* fix(security): implement `ParseConfig` rules to fix unlimited binary data attachments which could lead
to denial of service. See [Github Advisory](https://github.com/Totodore/socketioxide/security/advisories/GHSA-55mf-67qm-4wpg).
* deps: bump `socketioxide-core` to 0.19

# socketioxide-parser-common 0.17.1
* deps: bump `socketioxide-core` to 0.18

# socketioxide-parser-common 0.17
* deps: bump `socketioxide-core` to 0.17
* MSRV: rust-version is now 1.86 with edition 2024

# socketioxide-parser-common 0.16.1
* fix: clone partial packets when keeping them to avoid holding a reference to the ws read buffer for too long. Otherwise it cause the
ws read buffer to grows indefinitely in a many binary packets scenario.

# socketioxide-parser-common 0.16.0
* feat(*breaking*): remote adapters
