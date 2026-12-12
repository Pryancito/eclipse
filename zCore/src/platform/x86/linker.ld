ENTRY(_start)

KERNEL_BEGIN = 0xffffff0000000000;

SECTIONS {

  . = KERNEL_BEGIN;

  .text ALIGN(4K):
  {
    stext = .;
    _copy_user_start = .;
    *(.text.copy_user)
    _copy_user_end = .;
    *(.text .text.*)
    etext = .;
  }

  .rodata ALIGN(4K):
  {
    /* srodata..erodata, with stext..etext, is what hunter hashes as the
       kernel's code (zCore/src/boot_integrity.rs). */
    srodata = .;
    *(.rodata .rodata.*)
    *(.srodata .srodata.*)
    *(.data.rel.ro .data.rel.ro.*)
    /* The exception table of `kernel_hal::uaccess`: (faulting
       instruction, fixup, kind) records the user-access primitives
       register, searched by the kernel page-fault entry. Read-only
       data, inside srodata..erodata. */
    . = ALIGN(8);
    __ex_table_start = .;
    KEEP(*(__ex_table))
    __ex_table_end = .;
    erodata = .;
  }

  .kcounter.desc ALIGN(4K):
  {
    PROVIDE_HIDDEN(kcounters_desc_vmo_start = .);
    KEEP(*(.kcounter.desc.header))
    QUAD(kcounters_desc_end - kcounters_desc_start);
    ASSERT(. - kcounters_desc_vmo_start == 24, "wrong size of the kcounter descriptor VMO header");

    PROVIDE_HIDDEN(kcounters_desc_start = .);
    KEEP(*(SORT_BY_NAME(.kcounter.desc.*)))
    PROVIDE_HIDDEN(kcounters_desc_end = .);
  } :rodata

  /* Reserved, zero-filled slot for the in-kernel symbol table. The post-link
     step (tools/gen_ksyms.py, driven from the Makefile) patches the real table
     in with `llvm-objcopy --update-section`. The reservation never changes
     size, so nothing in the image shifts and one link is still enough. It must
     be PROGBITS and inside a PT_LOAD for rboot to load it -- see zCore/src/ksyms.rs. */
  .ksyms ALIGN(4K):
  {
    PROVIDE_HIDDEN(ksyms_start = .);
    KEEP(*(.ksyms))
    PROVIDE_HIDDEN(ksyms_end = .);
  }

  .data ALIGN(4K):
  {
    *(.data .data.*)
    *(.sdata .sdata.*)
  }

  .got ALIGN(4K):
  {
    *(.got .got.*)
  }

  .bss ALIGN(4K):
  {
    PROVIDE_HIDDEN(kcounters_arena_start = .);
    KEEP(*(SORT_BY_NAME(.bss.kcounter.*)))
    PROVIDE_HIDDEN(kcounters_arena_end = .);
    ASSERT(kcounters_arena_end - kcounters_arena_start == (kcounters_desc_end - kcounters_desc_start) * 8 / 64,
          "kcounters_arena size mismatch");

    *(.bss .bss.*)
    *(.sbss .sbss.*)
  }
}
