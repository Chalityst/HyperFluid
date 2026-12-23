"""Build kernel.c with a Windows gcc: python build.py <out>"""
import struct, subprocess, sys, pathlib, tempfile
here = pathlib.Path(__file__).parent
with tempfile.TemporaryDirectory() as t:
    t = pathlib.Path(t)
    (t / "s.s").write_text(".globl start\n.section .text.start,\"x\"\nstart:\n mov %rsp,%rdi\n and $-16,%rsp\n call bench\n")
    (t / "l.ld").write_text("ENTRY(start)\nSECTIONS { . = 0x400078; .all : { *(.text.start) *(.text*) *(.rdata*) *(.data*) *(.bss*) *(COMMON) . = ALIGN(16); BYTE(0) } /DISCARD/ : { *(.*) } }\n")
    subprocess.run(["gcc", "-O2", "-mabi=sysv", "-ffreestanding", "-fno-builtin", "-fno-tree-loop-distribute-patterns", "-fno-stack-protector", "-mno-stack-arg-probe", "-fno-asynchronous-unwind-tables", "-mno-sse", "-c", here / "kernel.c", "-o", t / "k.o"], check=True)
    subprocess.run(["gcc", "-c", t / "s.s", "-o", t / "s.o"], check=True)
    subprocess.run(["ld", "-T", t / "l.ld", "--image-base", "0", t / "s.o", t / "k.o", "-o", t / "k.exe"], check=True)
    subprocess.run(["objcopy", "-O", "binary", "-j", ".all", t / "k.exe", t / "k.bin"], check=True)
    code = (t / "k.bin").read_bytes()
size = 0x78 + len(code)
elf = b"\x7fELF\2\1\1" + bytes(9) + struct.pack("<HHIQQQIHHHHHH", 2, 62, 1, 0x400078, 64, 0, 0, 64, 56, 1, 0, 0, 0)
elf += struct.pack("<IIQQQQQQ", 1, 7, 0, 0x400000, 0x400000, size, size, 4096)
pathlib.Path(sys.argv[1]).write_bytes(elf + code)
print(sys.argv[1], size, "bytes")
