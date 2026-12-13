/* nRF52840, application at the start of flash (flashed with a debug probe). */
MEMORY
{
  FLASH   : ORIGIN = 0x00000000, LENGTH = 0xDD000
  /* Pairing data and settings. These three pages are also the "application
     data" area that Nordic's bootloader preserves across updates. */
  STORAGE : ORIGIN = 0x000DD000, LENGTH = 12K
  RAM     : ORIGIN = 0x20000000, LENGTH = 256K
}

__storage_start = ORIGIN(STORAGE);
__storage_end = ORIGIN(STORAGE) + LENGTH(STORAGE);
