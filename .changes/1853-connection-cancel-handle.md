### Added

- A connection hands out a cancel handle that ends its running statement from another thread: `Connection::cancel_handle()` in Rust and `relate_conn_cancel_handle`, `relate_cancel_handle_cancel` and `relate_cancel_handle_free` in the C ABI. A cancel ends the statement with the ordinary cancellation error, does nothing between statements, never waits for the connection, and a handle may outlive its connection (ADR-0906, REL8-195).
