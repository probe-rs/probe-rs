`probe-rs serve` now refuses read requests that need more than 128 MiB of memory on the server. Set `max_read_size` in the server configuration to change the limit.
