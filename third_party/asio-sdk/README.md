# Steinberg ASIO SDK interface headers

Three interface headers from the Steinberg ASIO SDK 2.3
(<https://github.com/audiosdk/asio>, `common/`, commit
`496a0765b8bb9c26f764f22f9a9712a937177db2`), unmodified:
`asio.h`, `asiosys.h`, `iasiodrv.h`.

Steinberg dual-licenses the SDK (`LICENSE.txt`). Audivane uses it under the
GNU General Public License version 3 (`LICENSE-GPL-3.0.txt`). The player output
driver (`crates/player-out`) implements the driver interface these headers
define; its Rust definitions follow them, so that crate is covered by GPLv3
as well as AGPL-3.0 (each license's section 13 allows the combination).

The headers are reference material for the interface definitions; nothing
compiles them.
