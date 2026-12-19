//! Runs real compiler-generated AArch64 ELF executables (see guest/).

use hf_core::linux::{Outcome, Process, DEFAULT_RAM};

const SELFTEST: &[u8] = include_bytes!("fixtures/selftest.elf");

#[test]
fn selftest_elf_passes_all_checks() {
    let mut p = Process::from_elf(SELFTEST, &["selftest", "hello", "android"], &["HOME=/"], DEFAULT_RAM, None).unwrap();
    let mut out = Vec::new();
    let r = p.run(&mut out, 100_000_000).expect("guest faulted");
    let out = String::from_utf8_lossy(&out);
    assert_eq!(r, Outcome::Exited(0), "guest output:\n{out}");
    assert!(out.contains(r#"argc=3 args=["selftest", "hello", "android"]"#), "{out}");
    assert!(out.contains("0 checks failed"), "{out}");
    assert!(!out.contains("FAIL"), "{out}");
}

#[test]
fn rejects_other_architectures_and_non_elf_files() {
    let mut riscv = SELFTEST.to_vec();
    riscv[18] = 243; // EM_RISCV
    assert!(Process::from_elf(&riscv, &[], &[], DEFAULT_RAM, None).err().unwrap().contains("AArch64 or x86-64"));
    assert!(Process::from_elf(b"not an elf", &[], &[], DEFAULT_RAM, None).is_err());
}
