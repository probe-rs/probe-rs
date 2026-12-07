Fixed unbounded memory use of the DAP server when a client sends a header line without a line end. A header line longer than 4 KiB now ends the session with an error.
