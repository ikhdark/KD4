# mp4parse vendor source

Imported from the MPL-2.0 mp4parse 0.17.0 crate archive.
Upstream revision: `412bc1775bb03159bf914c6a8b716a5c94625dba`.
Crate SHA-256: `63a35203d3c6ce92d5251c77520acb2e57108c88728695aa883f70023624c570`.

The local library exposes whether an AVIF primary image selected an alpha item
even when no usable alpha bytes survive, and exposes the primary pixel extents
without FFI pointers. The image crate consumes these APIs. Upstream package
integration fixture data is not copied into the KD4 checkout.
