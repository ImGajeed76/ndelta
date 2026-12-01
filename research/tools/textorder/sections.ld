/* The dist build's read-only sections in a fixed order (lld, with --symbol-ordering-file; see Cargo.toml):
   .rodata before .gcc_except_table. Left to the linker, the order follows whichever the first function the
   compiler emits refers to, so an unrelated change could move every table the decoder reads by 50 KB, across
   the 64 KiB windows a process faults its file in by (lib round 46: +56 KB peak memory on every decode).
   And .init, .fini and .iplt, which every run touches (start-up, exit, each call of a C library function its
   CPU picks a variant of), on a 64 KiB window of their own after .text: at the end of .text their window held
   up to 15 pages of cold code, faulted in with them (lib round CLI-4; the cost is file padding, not memory).
   And the C library's read-only data (libc.a, libgcc: the start-up and exit tables every run reads) in an output
   section of its own before .rodata: placed by the linker among .rodata, it came after ndelta's strings (panic
   locations' file names, merged into one section with libc's own), so any growth of those moved every C table and
   could take one across a 64 KiB window (cleanupC C2: 794 B of new file names, +64 KB peak on one-thread decodes).
   Now their addresses depend only on the C library and the few bytes of relocations before them, and ndelta's
   ordered tables start at a fixed address after them: ndelta's strings move only what follows them. Its own
   section also keeps libc's strings out of the merge with ndelta's.
   INSERT keeps the rest of the default layout. */
SECTIONS
{
  .rodata.c : {
    *libc.a:*(.rodata .rodata.*)
    *libgcc_eh.a:*(.rodata .rodata.*)
    *libgcc.a:*(.rodata .rodata.*)
  }
} INSERT BEFORE .rodata;
SECTIONS
{
  .gcc_except_table : { *(.gcc_except_table .gcc_except_table.*) }
} INSERT AFTER .rodata;
SECTIONS
{
  .init : ALIGN(0x10000) { KEEP (*(SORT_NONE(.init))) }
} INSERT AFTER .text;
