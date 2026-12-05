use std::io::{Read, Seek};
use zip::{
    ZipArchive,
    read::{ArchiveOffset, Config},
    result::ZipResult,
};

/// Packages start at offset zero. Avoid the ZIP64 offset search affected by
/// GHSA-w972-8m6f-772m.
pub(crate) fn open<R: Read + Seek>(input: R) -> ZipResult<ZipArchive<R>> {
    ZipArchive::with_config(
        Config {
            archive_offset: ArchiveOffset::Known(0),
        },
        input,
    )
}
