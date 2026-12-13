/* nRF52840 Dongle with Nordic's open bootloader: the MBR owns the first
   page, the bootloader lives from 0xE0000 up. */
MEMORY
{
  FLASH   : ORIGIN = 0x00001000, LENGTH = 0xDC000
  STORAGE : ORIGIN = 0x000DD000, LENGTH = 12K
  /* The MBR reserves the first 8 bytes of RAM. The last 64 bytes stay
     unused: when the bootloader hands over it switches to our stack and
     then pops 16 bytes from above it, which faults if the stack starts at
     the very end of RAM. */
  RAM     : ORIGIN = 0x20000008, LENGTH = 256K - 8 - 64
}

__storage_start = ORIGIN(STORAGE);
__storage_end = ORIGIN(STORAGE) + LENGTH(STORAGE);
