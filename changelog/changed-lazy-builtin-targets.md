Registering a plugin that adds targets no longer decodes the built-in targets. They are decoded the first time `Registry::from_builtin_families()` is called.
