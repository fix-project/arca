use super::*;

#[derive(Default)]
pub(crate) struct Collector;

pub(super) fn collect(
    storage: &dyn Storage,
    request: CouponRequest,
    _: Option<&mut Collector>,
) -> Option<Tree> {
    let CouponRequest {
        rule,
        lhs,
        mut rhs,
        witnesses: _witnesses,
        author,
    } = request;
    if !trust::is_kernel_author(author) {
        return None;
    }
    let bytes = storage.get_blob(Blob::try_from(rule).ok()?).ok()?;
    let kind = match u64::from_le_bytes(bytes.as_ref().try_into().ok()?) {
        0 | 1 | 6 | 9..=15 => 0,
        5 => {
            if Tree::try_from(lhs).is_ok_and(|tree| tree.is_tag())
                && let Ok(tree) = Tree::try_from(rhs)
            {
                rhs = storage.tag_tree(tree).into();
            }
            1
        }
        7 => 1,
        3 | 8 => 3,
        2 => 4,
        _ => return None,
    };
    Some(storage.certificate(kind, lhs, rhs))
}
