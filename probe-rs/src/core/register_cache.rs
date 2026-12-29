//! The registers of a halted core.

use std::collections::HashMap;

use super::{RegisterId, RegisterValue};
use crate::probe::{CommandResult, queue::Handle};

/// The value that a register of the halted core has for its program.
#[derive(Debug)]
pub(crate) enum CachedValue {
    Known(RegisterValue),

    /// A read that is scheduled, whose result was not fetched yet.
    Deferred(Handle<CommandResult>),
}

#[derive(Debug)]
struct CacheEntry {
    value: CachedValue,

    /// Whether the register of the core holds something else, so that the value has to be written
    /// back before the core runs.
    dirty: bool,
}

/// The values that the registers of a halted core have for its program.
///
/// A clean value is a copy of the register. A dirty value is the only one: debug access overwrote
/// the register, or the value was not written to it yet. Only the architecture code knows when a
/// dirty value is written back or lost its meaning, so other code only forgets clean values.
#[derive(Debug, Default)]
pub(crate) struct RegisterCache {
    entries: HashMap<RegisterId, CacheEntry>,
}

impl RegisterCache {
    /// Returns what is known about the value of `register`.
    pub(crate) fn get(&self, register: RegisterId) -> Option<&CachedValue> {
        self.entries.get(&register).map(|entry| &entry.value)
    }

    /// Returns the value of `register`, unless its read was not fetched yet.
    pub(crate) fn known(&self, register: RegisterId) -> Option<RegisterValue> {
        match self.get(register)? {
            CachedValue::Known(value) => Some(*value),
            CachedValue::Deferred(_) => None,
        }
    }

    /// Stores the value that `register` of the core holds.
    pub(crate) fn store(&mut self, register: RegisterId, value: RegisterValue) {
        self.insert(register, CachedValue::Known(value), false);
    }

    /// Stores the value that `register` of the core holds, unless the architecture code already
    /// stored it.
    pub(crate) fn store_if_absent(&mut self, register: RegisterId, value: RegisterValue) {
        self.entries.entry(register).or_insert(CacheEntry {
            value: CachedValue::Known(value),
            dirty: false,
        });
    }

    /// Stores a value that `register` of the core does not hold, or soon does not hold any more.
    pub(crate) fn store_dirty(&mut self, register: RegisterId, value: RegisterValue) {
        self.insert(register, CachedValue::Known(value), true);
    }

    /// Stores a scheduled read of `register`.
    pub(crate) fn store_deferred(&mut self, register: RegisterId, read: Handle<CommandResult>) {
        self.insert(register, CachedValue::Deferred(read), false);
    }

    fn insert(&mut self, register: RegisterId, value: CachedValue, dirty: bool) {
        self.entries.insert(register, CacheEntry { value, dirty });
    }

    /// Returns the value of `register`, and fetches the result of a scheduled read with `fetch`.
    /// Forgets the register if that fails.
    pub(crate) fn resolve<E>(
        &mut self,
        register: RegisterId,
        fetch: impl FnOnce(Handle<CommandResult>) -> Result<RegisterValue, E>,
    ) -> Option<Result<RegisterValue, E>> {
        let entry = self.entries.remove(&register)?;
        let value = match entry.value {
            CachedValue::Known(value) => value,
            CachedValue::Deferred(read) => match fetch(read) {
                Ok(value) => value,
                Err(error) => return Some(Err(error)),
            },
        };
        self.insert(register, CachedValue::Known(value), entry.dirty);
        Some(Ok(value))
    }

    /// Records that the register of the core is overwritten. Its value must be in the cache.
    pub(crate) fn mark_dirty(&mut self, register: impl Into<RegisterId>) {
        let register = register.into();
        self.entries
            .get_mut(&register)
            .unwrap_or_else(|| {
                panic!("Register {register:?} is not in cache. This is a bug, please report it.")
            })
            .dirty = true;
    }

    /// Records that the value of `register` was written back.
    pub(crate) fn mark_clean(&mut self, register: RegisterId) {
        if let Some(entry) = self.entries.get_mut(&register) {
            entry.dirty = false;
        }
    }

    /// Returns whether the value of `register` has to be written back.
    pub(crate) fn is_dirty(&self, register: impl Into<RegisterId>) -> bool {
        self.entries
            .get(&register.into())
            .is_some_and(|entry| entry.dirty)
    }

    /// Returns the registers that have to be written back.
    pub(crate) fn dirty_registers(&self) -> impl Iterator<Item = RegisterId> {
        self.entries
            .iter()
            .filter(|(_, entry)| entry.dirty)
            .map(|(register, _)| *register)
    }

    /// Forgets `register`, also if its value was not written back.
    pub(crate) fn discard_register(&mut self, register: RegisterId) {
        self.entries.remove(&register);
    }

    /// Forgets every register, also the values that were not written back.
    pub(crate) fn discard(&mut self) {
        self.entries.clear();
    }

    /// Forgets `register`, unless its value has to be written back.
    pub(crate) fn forget_clean_register(&mut self, register: RegisterId) {
        if !self.is_dirty(register) {
            self.discard_register(register);
        }
    }

    /// Forgets every register, except the values that have to be written back.
    pub(crate) fn forget_clean(&mut self) {
        self.entries.retain(|_, entry| entry.dirty);
    }
}

#[cfg(test)]
mod tests {
    use super::{RegisterCache, RegisterId, RegisterValue};
    use crate::probe::queue::Handle;

    const REGISTER: RegisterId = RegisterId(3);

    fn known(cache: &RegisterCache) -> Option<u32> {
        cache.known(REGISTER).map(|value| value.try_into().unwrap())
    }

    #[test]
    fn a_dirty_register_stays_dirty_when_its_deferred_value_arrives() {
        let mut cache = RegisterCache::default();
        cache.store_deferred(REGISTER, Handle::unconverted());
        cache.mark_dirty(REGISTER);
        assert_eq!(known(&cache), None);

        let value = cache.resolve(REGISTER, |_| Ok::<_, ()>(RegisterValue::U32(5)));

        assert!(matches!(value, Some(Ok(RegisterValue::U32(5)))));
        assert_eq!(known(&cache), Some(5));
        assert!(cache.is_dirty(REGISTER));
    }

    #[test]
    fn a_register_whose_deferred_read_fails_is_forgotten() {
        let mut cache = RegisterCache::default();
        cache.store_deferred(REGISTER, Handle::unconverted());

        let value = cache.resolve(REGISTER, |_| Err("failed"));

        assert!(matches!(value, Some(Err("failed"))));
        assert!(cache.get(REGISTER).is_none());
    }

    #[test]
    fn a_value_that_is_not_written_back_is_only_lost_when_discarded() {
        let mut cache = RegisterCache::default();
        cache.store_dirty(REGISTER, RegisterValue::U32(5));
        cache.store(RegisterId(4), RegisterValue::U32(6));

        cache.store_if_absent(REGISTER, RegisterValue::U32(7));
        cache.forget_clean_register(REGISTER);
        cache.forget_clean();

        assert_eq!(known(&cache), Some(5));
        assert!(cache.is_dirty(REGISTER));
        assert!(cache.get(RegisterId(4)).is_none());

        cache.discard();
        assert!(cache.get(REGISTER).is_none());
    }
}
