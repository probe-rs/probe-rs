//! The registers of a halted core, for architectures whose debug access overwrites registers.

use std::{collections::HashMap, fmt::Debug, hash::Hash};

#[derive(Debug)]
struct Entry<V> {
    value: V,

    /// Whether the register of the core holds something else, so that the value has to be written
    /// back before the core runs.
    dirty: bool,
}

/// The values that the registers of a halted core have for its program.
#[derive(Debug)]
pub(crate) struct RegisterCache<R, V> {
    entries: HashMap<R, Entry<V>>,
}

impl<R, V> Default for RegisterCache<R, V> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }
}

impl<R: Copy + Eq + Hash + Debug, V> RegisterCache<R, V> {
    pub(crate) fn get(&self, register: R) -> Option<&V> {
        self.entries.get(&register).map(|entry| &entry.value)
    }

    /// Returns the value of a register that is in the cache.
    pub(crate) fn value_mut(&mut self, register: R) -> &mut V {
        &mut self.entry(register).value
    }

    /// Stores the value that `register` of the core holds.
    pub(crate) fn store(&mut self, register: R, value: V) {
        let dirty = false;
        self.entries.insert(register, Entry { value, dirty });
    }

    /// Stores a value that is not written to `register` of the core yet.
    fn store_dirty(&mut self, register: R, value: V) {
        let dirty = true;
        self.entries.insert(register, Entry { value, dirty });
    }

    /// Records that the register of the core is overwritten. Its value must be in the cache.
    pub(crate) fn mark_dirty(&mut self, register: impl Into<R>) {
        self.entry(register.into()).dirty = true;
    }

    fn mark_clean(&mut self, register: R) {
        self.entry(register).dirty = false;
    }

    /// Returns the registers that have to be written back.
    pub(crate) fn dirty_registers(&self) -> impl Iterator<Item = R> {
        let dirty = self.entries.iter().filter(|(_, entry)| entry.dirty);
        dirty.map(|(register, _)| *register)
    }

    pub(crate) fn remove(&mut self, register: R) {
        self.entries.remove(&register);
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
    }

    fn entry(&mut self, register: R) -> &mut Entry<V> {
        self.entries.get_mut(&register).unwrap_or_else(|| {
            panic!("Register {register:?} is not in cache. This is a bug, please report it.")
        })
    }
}

/// Register access that goes through a [`RegisterCache`].
pub(crate) trait CachedRegisters {
    type Register: Copy + Eq + Hash + Debug;
    type Value;
    type Error;

    fn register_cache(&mut self) -> &mut RegisterCache<Self::Register, Self::Value>;

    /// Reads a register of the core.
    fn read_uncached(&mut self, register: Self::Register) -> Result<Self::Value, Self::Error>;

    /// Writes the cached value of `register` to the core. This can make other registers dirty.
    fn write_back_register(&mut self, register: Self::Register) -> Result<(), Self::Error>;

    /// Returns the dirty register to write back first. Registers that debug access overwrites come
    /// last.
    fn next_to_write_back(&self) -> Option<Self::Register>;

    /// Reads a register, unless it is in the cache.
    fn read_cached(&mut self, register: Self::Register) -> Result<&mut Self::Value, Self::Error> {
        if self.register_cache().get(register).is_none() {
            let value = self.read_uncached(register)?;
            self.register_cache().store(register, value);
        }
        Ok(self.register_cache().value_mut(register))
    }

    /// Writes a register. The core gets the value from [`Self::write_back_registers`].
    fn write_cached(&mut self, register: Self::Register, value: Self::Value) {
        self.register_cache().store_dirty(register, value);
    }

    /// Saves a register that debug access is about to overwrite.
    fn prepare_for_clobber(&mut self, register: Self::Register) -> Result<(), Self::Error> {
        self.read_cached(register)?;
        self.register_cache().mark_dirty(register);
        Ok(())
    }

    /// Writes every dirty register back. Call it before the core runs.
    fn write_back_registers(&mut self) -> Result<(), Self::Error> {
        while let Some(register) = self.next_to_write_back() {
            self.write_back_register(register)?;
            self.register_cache().mark_clean(register);
        }
        Ok(())
    }
}
