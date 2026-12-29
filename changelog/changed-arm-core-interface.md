`ArmMemoryInterface::get_arm_debug_interface` now returns an `ArmCoreInterface`. Probe drivers implement `ProbeMemoryInterface` instead of `ArmMemoryInterface`, and return it in a `CoreMemory`.
