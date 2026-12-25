use std::time::Duration;

use crate::{Error, Frame, Metadata, Result, Source};

/// No file can be opened here, so there's never one of these.
pub(crate) enum Reader {}

impl Reader {
    pub(crate) fn open(_source: Source<'_>) -> Result<(Self, Metadata)> {
        Err(Error::Unsupported)
    }

    pub(crate) fn frame_at(&self, _time: Duration, _size: (u32, u32)) -> Result<Frame> {
        match *self {}
    }
}
