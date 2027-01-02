# smb-transport, vendored

Upstream: [`smb-transport` 0.12.1](https://crates.io/crates/smb-transport)
(MIT), part of [smb-rs](https://github.com/afiffon/smb-rs). Copied here for one
change; `[patch.crates-io]` in the workspace makes `smb` use it.

## Why

The worker of `smb` ends a connection only for `TransportError::NotConnected`.
It logs every other error and reads again. Upstream reports `NotConnected` for
an end of stream and an aborted connection, but not for a **reset** one (RST), a
broken pipe or a TCP timeout. Those come back on every read, so the worker never
ended: it kept a CPU core busy, wrote gigabytes of log within minutes, and the
requests in flight never learned that their connection was gone.

Seen on 2027-01-02 on Windows, with a real mount and a server that reset the
connection.

## The change

`map_tcp_error` in `src/tcp/transport.rs`: every error of an established
connection except `WouldBlock` is `NotConnected`. A read or write that failed
half way leaves the stream in the middle of a message, so there is nothing to
go on with either way.

Tests: `a_reset_connection_is_reported_as_gone` and, against a real server,
`a_reset_connection_is_replaced_without_an_error`, both in
`crates/mydrives-backend-smb`. Drop this copy once upstream does the same.
