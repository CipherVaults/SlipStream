# SlipStream's librqbit integration

This copy is based on the librqbit 8.1.1 crates.io release from upstream revision
`00b97485160ff5b5aa2b379ea0815d568ec665f0`. Cargo uses it through a workspace
patch and the Apache 2.0 license is included.

The local changes supply hooks for SlipStream's HTTP tracker client, dynamic
peer blocklist/banlist, live peer injection and IP disconnection, other-seed
counting, and verified metadata paths. The piece scheduler honors explicit
per-file priority ordering (including alongside sequential mode) and can place
the first and last pieces of selected files ahead of file interiors. The
storage backend receives a notification when the selected data is ready to seed.
Torrent initialization checks honor per-torrent cancellation tokens so pausing,
stopping, or removing an initializing torrent aborts promptly without leaking
background tasks, and `Session::delete` awaits initialization teardown before
returning. `SessionOptions` also supports `bind_ip` (binding TCP listener,
outgoing peer sockets, UDP/HTTP trackers, and DHT to a specific interface IP)
and `offline_mode` (disabling listeners, DHT, UPnP, UDP trackers, and outgoing
connects). Manual peer additions are stored behind a lock and applied on
unpause / live transitions, and peer bans clean up in-flight requests and PEX
state.
