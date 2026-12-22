//! The registers that a debugger saved from a halted core.

use std::{collections::HashMap, convert::Infallible, fmt::Debug, hash::Hash};

/// The value that a register of the halted core has for its program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CachedValue<V, D> {
    Known(V),

    /// A read that is scheduled, whose result was not fetched yet.
    Deferred(D),
}

#[derive(Debug)]
struct CacheEntry<V, D> {
    value: CachedValue<V, D>,

    /// Whether the debugger overwrote the register of the core, so that the value has to be written
    /// back before the core runs.
    dirty: bool,
}

/// The values that registers of a halted core have for its program.
///
/// Debug access can overwrite registers of the core. Such a register is saved here first and marked
/// dirty, then the architecture code writes it back before the core runs.
#[derive(Debug)]
pub(crate) struct RegisterCache<R, V, D = Infallible> {
    entries: HashMap<R, CacheEntry<V, D>>,
}

impl<R, V, D> Default for RegisterCache<R, V, D> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }
}

impl<R: Copy + Eq + Hash + Debug, V: Copy, D> RegisterCache<R, V, D> {
    /// Stores the value that `register` of the core holds.
    pub(crate) fn store(&mut self, register: R, value: V) {
        self.insert(register, CachedValue::Known(value));
    }

    /// Stores a scheduled read of `register`.
    pub(crate) fn store_deferred(&mut self, register: R, read: D) {
        self.insert(register, CachedValue::Deferred(read));
    }

    fn insert(&mut self, register: R, value: CachedValue<V, D>) {
        self.entries.insert(
            register,
            CacheEntry {
                value,
                dirty: false,
            },
        );
    }

    /// Returns what is known about the value of `register`.
    pub(crate) fn get(&self, register: R) -> Option<&CachedValue<V, D>> {
        self.entries.get(&register).map(|entry| &entry.value)
    }

    /// Returns the value of `register`, and fetches the result of a scheduled read with `fetch`.
    /// Forgets the register if that fails.
    pub(crate) fn resolve<E>(
        &mut self,
        register: R,
        fetch: impl FnOnce(D) -> Result<V, E>,
    ) -> Option<Result<V, E>> {
        let entry = self.entries.remove(&register)?;
        let value = match entry.value {
            CachedValue::Known(value) => value,
            CachedValue::Deferred(read) => match fetch(read) {
                Ok(value) => value,
                Err(error) => return Some(Err(error)),
            },
        };
        self.entries.insert(
            register,
            CacheEntry {
                value: CachedValue::Known(value),
                dirty: entry.dirty,
            },
        );
        Some(Ok(value))
    }

    /// Records that the register of the core is overwritten. Its value must be in the cache.
    pub(crate) fn mark_dirty(&mut self, register: impl Into<R>) {
        let register = register.into();
        self.entries
            .get_mut(&register)
            .unwrap_or_else(|| {
                panic!("Register {register:?} is not in cache. This is a bug, please report it.")
            })
            .dirty = true;
    }

    /// Returns the registers that have to be written back.
    pub(crate) fn dirty_registers(&self) -> Vec<R> {
        self.entries
            .iter()
            .filter(|(_, entry)| entry.dirty)
            .map(|(register, _)| *register)
            .collect()
    }

    /// Returns whether no register is in the cache.
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Forgets `register`.
    pub(crate) fn remove(&mut self, register: R) {
        self.entries.remove(&register);
    }

    /// Forgets every register.
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::{CachedValue, RegisterCache};

    #[test]
    fn a_dirty_register_stays_dirty_when_its_deferred_value_arrives() {
        let mut cache = RegisterCache::<u8, u32, &str>::default();
        cache.store_deferred(3, "read");
        cache.mark_dirty(3);

        let value = cache.resolve(3, |read| {
            assert_eq!(read, "read");
            Ok::<_, ()>(5)
        });

        assert_eq!(value, Some(Ok(5)));
        assert_eq!(cache.get(3), Some(&CachedValue::Known(5)));
        assert_eq!(cache.dirty_registers(), [3]);
    }

    #[test]
    fn a_register_whose_deferred_read_fails_is_forgotten() {
        let mut cache = RegisterCache::<u8, u32, ()>::default();
        cache.store_deferred(3, ());

        assert_eq!(cache.resolve(3, |()| Err("failed")), Some(Err("failed")));
        assert!(cache.is_empty());
    }
}
