//! The current delegation group of a stored row.
use super::*;

pub(super) async fn current_group_on<C: ConnectionTrait>(
    _db: &C,
    row: &group_row::Model,
) -> Result<Box<DelegationGroup>, DbErr> {
    Ok(Box::new(decode_group(row)?))
}
