use crate::{target::Target, Error, Result, Route};

pub(crate) fn routes(_target: &Target) -> Result<Vec<Route>> {
    Err(Error::Unsupported)
}
