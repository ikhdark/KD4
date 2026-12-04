use hyper_util::client::legacy::connect::dns::{AddressBatches, Name};

use crate::dns::DynResolver;
use crate::error::BoxError;

pub(super) async fn resolve(resolver: &DynResolver, name: Name) -> Result<AddressBatches, BoxError> {
    resolver.address_batches(name).await
}
