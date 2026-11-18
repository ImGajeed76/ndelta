/* The dist build's read-only sections in a fixed order (lld, with --symbol-ordering-file; see Cargo.toml):
   .rodata before .gcc_except_table. Left to the linker, the order follows whichever the first function the
   compiler emits refers to, so an unrelated change could move every table the decoder reads by 50 KB, across
   the 64 KiB windows a process faults its file in by (lib round 46: +56 KB peak memory on every decode).
   And .init, .fini and .iplt, which every run touches (start-up, exit, each call of a C library function its
   CPU picks a variant of), on a 64 KiB window of their own after .text: at the end of .text their window held
   up to 15 pages of cold code, faulted in with them (lib round CLI-4; the cost is file padding, not memory).
   INSERT keeps the rest of the default layout. */
SECTIONS
{
  .gcc_except_table : { *(.gcc_except_table .gcc_except_table.*) }
} INSERT AFTER .rodata;
SECTIONS
{
  .init : ALIGN(0x10000) { KEEP (*(SORT_NONE(.init))) }
} INSERT AFTER .text;
