MEMORY
{
  /* STM32F411CEU6: 512K flash, 128K RAM. NOTE K = KiBi = 1024 bytes */
  /* The last 128K of flash (sector 7, 0x0806_0000) holds the saved settings
     (firmware/src/settings.rs), so the program may only use the first 384K. */
  FLASH : ORIGIN = 0x08000000, LENGTH = 384K
  RAM   : ORIGIN = 0x20000000, LENGTH = 128K
}

/* This is where the call stack will be allocated. */
/* The stack is of the full descending type. */
/* NOTE Do NOT modify `_stack_start` unless you know what you are doing */
_stack_start = ORIGIN(RAM) + LENGTH(RAM);
