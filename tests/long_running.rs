use unidroid::{Emulator, Handle, Result};
#[path = "support/elf.rs"]
mod elf;

#[test]
fn loader_service_calls_do_not_grow_the_api_heap() -> Result<()> {
    let library = elf::TestLibrary::new(true, false);
    let mut emu = Emulator::builder().build()?;
    let module = emu.load_library(&library.0)?;
    let open = emu.find_symbol(module, "dlopen")?;
    let sym = emu.find_symbol(module, "dlsym")?;
    let error = emu.find_symbol(module, "dlerror")?;
    let addr = emu.find_symbol(module, "dladdr")?;
    let iterate = emu.find_symbol(module, "dl_iterate_phdr")?;
    let callback = emu.find_symbol(module, "answer")?;
    let path = emu.new_cstring(&library.0.to_string_lossy())?;
    let handle = emu.call_function(open, &[path, 0])?;
    let missing = emu.new_cstring("missing_every_time")?;
    let info = emu.malloc(32)?;
    let address = emu.find_symbol(module, "answer")?;

    for _ in 0..10 {
        assert_eq!(emu.call_function(sym, &[handle, missing])?, 0);
        assert_ne!(emu.call_function(error, &[])?, 0);
        assert_eq!(emu.call_function(addr, &[address, info])?, 1);
        assert_eq!(emu.call_function(iterate, &[callback, 0])?, 42);
    }
    let high_water = emu.heap_high_water_mark();
    for _ in 0..10_000 {
        assert_eq!(emu.call_function(sym, &[handle, missing])?, 0);
        assert_ne!(emu.call_function(error, &[])?, 0);
        assert_eq!(emu.call_function(addr, &[address, info])?, 1);
        assert_eq!(emu.call_function(iterate, &[callback, 0])?, 42);
    }
    assert_eq!(emu.heap_high_water_mark(), high_water);
    Ok(())
}

#[test]
fn api_heap_reuses_and_coalesces_freed_blocks() -> Result<()> {
    let library = elf::TestLibrary::new(true, false);
    let mut emu = Emulator::builder().build()?;
    emu.load_library(&library.0)?;
    let first = emu.malloc(32)?;
    let second = emu.malloc(48)?;
    emu.free(first);
    assert_eq!(emu.malloc(16)?, first);
    emu.free(second);
    emu.free(first);
    assert_eq!(emu.malloc(80)?, first);
    Ok(())
}

#[test]
fn weak_undefined_imports_resolve_to_zero() -> Result<()> {
    let library = elf::TestLibrary::new(true, false);
    let mut emu = Emulator::builder().build()?;
    let module = emu.load_library(&library.0)?;
    assert_eq!(emu.read_bytes(0x10000000 + 0x1620, 8)?, [0; 8]);
    assert_ne!(emu.find_symbol(module, "answer")?, 0);
    Ok(())
}

#[test]
fn released_handles_return_errors_from_the_rust_api() -> Result<()> {
    let mut emu = Emulator::builder().build()?;
    let handle = emu.new_string("released");
    emu.release(handle);
    let expected = "invalid handle 1: no live object (never created, or already released)";
    assert_eq!(emu.string(handle).unwrap_err().to_string(), expected);
    assert_eq!(
        emu.primitive_array(handle).unwrap_err().to_string(),
        expected
    );
    assert_eq!(emu.byte_array(handle).unwrap_err().to_string(), expected);
    assert_eq!(emu.object_array(handle).unwrap_err().to_string(), expected);
    assert_eq!(
        emu.new_object_array("java/lang/Object", &[handle])
            .unwrap_err()
            .to_string(),
        expected
    );
    assert!(emu.user_value::<()>(handle).is_none());
    let class = emu.class("example/Class");
    let objects = emu.new_object_array("java/lang/String", &[Handle(0)])?;
    let user = emu.new_object("example/User", ());
    for (handle, java_type) in [
        (class, "java/lang/Class"),
        (objects, "[Ljava/lang/String;"),
        (user, "example/User"),
    ] {
        assert_eq!(
            emu.string(handle).unwrap_err().to_string(),
            format!("invalid handle {}: {java_type}, not a string", handle.0)
        );
        assert_eq!(
            emu.primitive_array(handle).unwrap_err().to_string(),
            format!(
                "invalid handle {}: {java_type}, not a primitive array",
                handle.0
            )
        );
    }
    Ok(())
}

#[test]
fn api_object_arrays_are_stable_handles() -> Result<()> {
    let mut emu = Emulator::builder().build()?;
    let a = emu.new_string("a");
    let b = emu.new_string("b");
    let array = emu.new_object_array("java/lang/String", &[a, Handle(0), b])?;
    let actual = emu.object_array(array)?;
    assert_eq!(emu.string(actual[0])?, "a");
    assert_eq!(actual[1], Handle(0));
    assert_eq!(emu.string(actual[2])?, "b");
    emu.release(a);
    emu.release(b);
    let retained = emu.object_array(array)?;
    assert_eq!(emu.string(retained[0])?, "a");
    assert_eq!(emu.string(retained[2])?, "b");
    Ok(())
}

#[test]
fn spinning_single_threaded_guest_is_interrupted() -> Result<()> {
    let library = elf::TestLibrary::new(true, false);
    let mut emu = Emulator::builder().instruction_budget(1_000_000).build()?;
    let module = emu.load_library(&library.0)?;
    let answer = emu.find_symbol(module, "answer")?;
    emu.write_code(answer, &0x1400_0000u32.to_le_bytes())?;
    let error = emu.call_function(answer, &[]).unwrap_err();
    assert!(error.to_string().contains("budget"), "{error}");
    Ok(())
}

#[test]
fn cancelling_a_spinning_guest_stops_it() -> Result<()> {
    let library = elf::TestLibrary::new(true, false);
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut emu = Emulator::builder()
        // Safety net: without it a broken cancel flag would hang the test suite
        // instead of failing on the "cancelled" assertion below.
        .instruction_budget(100_000_000)
        .cancel_flag(cancel.clone())
        .build()?;
    let module = emu.load_library(&library.0)?;
    let answer = emu.find_symbol(module, "answer")?;
    emu.write_code(answer, &0x1400_0000u32.to_le_bytes())?;
    // `load_library` runs the module's init array through the same
    // cancel-aware call path, so arming the timer before setup would
    // intermittently cancel the loader instead of the spinning guest.
    let flag = cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(50));
        flag.store(true, std::sync::atomic::Ordering::Relaxed);
    });
    let error = emu.call_function(answer, &[]).unwrap_err();
    assert!(error.to_string().contains("cancelled"), "{error}");
    Ok(())
}
