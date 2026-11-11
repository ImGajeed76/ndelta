/* The dist build's read-only sections in a fixed order (lld, with --symbol-ordering-file; see Cargo.toml):
   .rodata before .gcc_except_table. Left to the linker, the order follows whichever the first function the
   compiler emits refers to, so an unrelated change could move every table the decoder reads by 50 KB, across
   the 64 KiB windows a process faults its file in by (lib round 46: +56 KB peak memory on every decode).
   INSERT keeps the rest of the default layout. */
SECTIONS
{
  .gcc_except_table : { *(.gcc_except_table .gcc_except_table.*) }
} INSERT AFTER .rodata;
