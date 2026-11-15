/* The memory a Zyn program sees (objectvm::programs::MEM_SIZE, 1 MiB).
   Below 0x1000 is unmapped; the host sets sp to the top. Code, read-only
   data, data and bss follow 0x1000; the heap runs from _end up to
   _heap_end, and the stack takes the last 256 KiB. */
ENTRY(_start)

MEMORY
{
  RAM : ORIGIN = 0x00001000, LENGTH = 0x000FF000
}

SECTIONS
{
  .text : { KEEP(*(.text._start)) *(.text .text.*) } > RAM
  .rodata : ALIGN(4) { *(.rodata .rodata.*) *(.srodata .srodata.*) } > RAM
  .data : ALIGN(4) { *(.data .data.*) *(.sdata .sdata.*) } > RAM
  .bss (NOLOAD) : ALIGN(4) {
    __global_pointer$ = . + 0x800;
    *(.sbss .sbss.*) *(.bss .bss.*) *(COMMON)
  } > RAM
  . = ALIGN(16);
  _end = .;
  _heap_end = 0x000C0000;
  /DISCARD/ : { *(.eh_frame) *(.eh_frame_hdr) *(.comment) }
}
