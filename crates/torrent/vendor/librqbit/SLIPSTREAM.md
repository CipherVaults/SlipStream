# SlipStream's librqbit integration

This copy is based on the librqbit 8.1.1 crates.io release from upstream revision
`00b97485160ff5b5aa2b379ea0815d568ec665f0`. Cargo uses it through a workspace
patch and the Apache 2.0 license is included.

The local changes supply hooks for SlipStream's HTTP tracker client, peer
blocklist, and verified metadata paths. The piece scheduler can place the first
and last pieces of selected files ahead of file interiors, and the storage
backend receives a notification when the selected data is ready to seed.
