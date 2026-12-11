extern crate alloc;

use crate::{
    EncodeView, ExecutionError, Handle, HandleView, ObjectView, Runtime, Storage, StorageError,
    Thunk, ThunkView, Tree,
};
use alloc::vec::Vec;

#[cfg(feature = "no_user_scheduler")]
pub(crate) mod local;

type Result<T> = core::result::Result<T, ExecutionError>;

#[doc(hidden)]
pub trait Rules {
    fn runtime(&self) -> &dyn Runtime;

    fn children(&self, children: &[Handle]) -> Result<Vec<Handle>> {
        children.iter().map(|&child| self.eval(child)).collect()
    }

    fn load(&self, input: Handle) -> Result<Handle> {
        let object = match input.view() {
            HandleView::Object(object) => *object,
            HandleView::Ref(reference) => reference.object_descriptor(),
            HandleView::Thunk(thunk) => match thunk.view() {
                ThunkView::Identification(reference) => reference.object_descriptor(),
                ThunkView::Application(reference) | ThunkView::Selection(reference) => {
                    reference.object_descriptor().into()
                }
            },
            HandleView::Encode(_) => return Err(StorageError::NotFound.into()),
        };
        let storage = self.runtime().storage();
        storage.load(object.into());
        match object.view() {
            ObjectView::Blob(blob) if !storage.has_blob(*blob) => {
                Err(StorageError::NotFound.into())
            }
            ObjectView::Tree(tree) if !storage.has_tree(*tree) => {
                Err(StorageError::NotFound.into())
            }
            _ => Ok(object.into()),
        }
    }

    fn eval(&self, input: Handle) -> Result<Handle> {
        self.eval_uncached(input)
    }

    fn eval_uncached(&self, input: Handle) -> Result<Handle> {
        match input.view() {
            HandleView::Object(object) if input.is_value() => self.load((*object).into()),
            HandleView::Object(object) => {
                let ObjectView::Tree(tree) = object.view() else {
                    return Err(StorageError::InvalidValueBit.into());
                };
                let storage = self.runtime().storage();
                let children = self.children(&storage.get_tree(*tree)?)?;
                let evaluated = storage.add_tree(&children);
                Ok(if tree.is_tag() {
                    storage.tag_tree(evaluated)
                } else {
                    evaluated
                }
                .into())
            }
            HandleView::Ref(_) | HandleView::Thunk(_) => Ok(input),
            HandleView::Encode(encode) => {
                let ready = match encode.view() {
                    EncodeView::Strict(thunk) => self.load(self.force(thunk)?)?,
                    EncodeView::Shallow(thunk) => {
                        let forced = self.force(thunk)?;
                        crate::api::reference(forced)
                            .map_err(|_| StorageError::InvalidValueBit)?
                            .into()
                    }
                };
                self.eval(ready)
            }
        }
    }

    fn think(&self, input: Thunk) -> Result<Handle> {
        let (reference, apply) = match input.view() {
            ThunkView::Identification(reference) => return Ok(reference.into()),
            ThunkView::Application(reference) => (reference, true),
            ThunkView::Selection(reference) => (reference, false),
        };
        let combination = Tree::try_from(self.eval(reference.object_descriptor().into())?)
            .map_err(|_| ExecutionError::InvalidApplication)?;
        if apply {
            self.apply(combination)
        } else {
            self.select(combination)
        }
    }

    fn force(&self, mut input: Thunk) -> Result<Handle> {
        loop {
            let result = self.think(input)?;
            input = match result.view() {
                HandleView::Ref(_) | HandleView::Object(_) => return Ok(result),
                HandleView::Thunk(thunk) => *thunk,
                HandleView::Encode(encode) => match encode.view() {
                    EncodeView::Strict(thunk) | EncodeView::Shallow(thunk) => thunk,
                },
            };
        }
    }

    fn apply(&self, combination: Tree) -> Result<Handle> {
        if !combination.as_handle().is_value() {
            return Err(ExecutionError::InvalidApplication);
        }
        let runtime = self.runtime();
        let coupon = runtime.execute(combination)?;
        Ok(claim(runtime.storage(), coupon, 2)?[1])
    }

    fn select(&self, combination: Tree) -> Result<Handle> {
        Ok(self.runtime().storage().select(combination)?)
    }
}

fn claim(storage: &dyn Storage, coupon: Tree, operation: u64) -> Result<[Handle; 2]> {
    let fields = storage.get_tree(coupon)?;
    let [author, reference] = *fields else {
        return Err(StorageError::InvalidValueBit.into());
    };
    if !coupon.is_tag() || !crate::arca::trust::is_kernel_author(author) {
        return Err(StorageError::InvalidValueBit.into());
    }
    let reference =
        crate::TreeRef::try_from(reference).map_err(|_| StorageError::InvalidValueBit)?;
    let claim = storage.get_tree(reference.object_descriptor())?;
    let [kind, input, result] = *claim else {
        return Err(StorageError::InvalidValueBit.into());
    };
    if !kind.same_encoding(
        &crate::Blob::literal(&operation.to_le_bytes())
            .unwrap()
            .into(),
    ) {
        return Err(StorageError::InvalidValueBit.into());
    }
    Ok([input, result])
}
