#![allow(dead_code)]

use embedded_storage::nor_flash::{NorFlash, ReadNorFlash};
use esp_storage::FlashStorage;
use esp_println::println;

pub const OTADATA_OFFSET: u32 = 0x0000_D000;
pub const OTA_0_OFFSET: u32   = 0x0001_0000;
pub const OTA_1_OFFSET: u32   = 0x0021_0000;
pub const SECTOR_SIZE: u32    = 4096;

#[repr(C, align(4))]
#[derive(Clone, Copy)]
pub struct EspOtaSelectEntry {
    pub ota_seq: u32,
    pub seq_label: [u8; 20],
    pub ota_state: u32,
    pub crc: u32,
}

fn esp_crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

pub struct OtaUpdater {
    flash: FlashStorage,
    pub target_offset: u32,
    pub current_write_offset: u32,
    pub next_seq: u32,
    leftover: [u8; 4],
    leftover_len: usize,
}

impl OtaUpdater {
    pub fn new() -> Self {
        let mut flash = FlashStorage::new();
        let mut otadata_buf = [0u8; 32];
        let _ = flash.read(OTADATA_OFFSET, &mut otadata_buf);

        let seq_0 = u32::from_le_bytes(otadata_buf[0..4].try_into().unwrap_or([0xFF; 4]));

        let (target_offset, next_seq) = if seq_0 == 0xFFFF_FFFF || seq_0 == 0 {
            println!("OTA: Bootloader fresh (seq {}). Target update -> OTA_1 (seq 1)", seq_0);
            (OTA_1_OFFSET, 1)
        } else if seq_0 % 2 == 1 {
            println!("OTA: Sedang aktif di OTA_1 (seq {}). Target update -> OTA_0 (seq {})", seq_0, seq_0 + 1);
            (OTA_0_OFFSET, seq_0 + 1)
        } else {
            println!("OTA: Sedang aktif di OTA_0 (seq {}). Target update -> OTA_1 (seq {})", seq_0, seq_0 + 1);
            (OTA_1_OFFSET, seq_0 + 1)
        };

        Self {
            flash,
            target_offset,
            current_write_offset: target_offset,
            next_seq,
            leftover: [0u8; 4],
            leftover_len: 0,
        }
    }

    pub fn write_chunk(&mut self, data: &[u8]) -> Result<(), ()> {
        let mut input = data;
        let mut buf = [0u8; 512];
        let mut buf_len = 0;

        // 1. Ambil sisa byte dari chunk sebelumnya jika ada
        if self.leftover_len > 0 {
            buf[..self.leftover_len].copy_from_slice(&self.leftover[..self.leftover_len]);
            buf_len = self.leftover_len;
            self.leftover_len = 0;
        }

        while !input.is_empty() || buf_len >= 4 {
            // Isi buffer sebanyak mungkin
            let to_copy = core::cmp::min(buf.len() - buf_len, input.len());
            if to_copy > 0 {
                buf[buf_len..buf_len + to_copy].copy_from_slice(&input[..to_copy]);
                buf_len += to_copy;
                input = &input[to_copy..];
            }

            // Hitung data yang kelipatan 4 byte (wajib 32-bit aligned untuk ESP32)
            let write_len = buf_len & !3;
            if write_len == 0 {
                break;
            }

            let mut written = 0;
            while written < write_len {
                // Hapus sektor baru jika offset menyentuh batas 4096 byte
                if self.current_write_offset % SECTOR_SIZE == 0 {
                    self.flash
                        .erase(self.current_write_offset, self.current_write_offset + SECTOR_SIZE)
                        .map_err(|e| {
                            println!("\x1b[31m[FLASH ERROR] Erase gagal di 0x{:08X}: {:?}\x1b[0m", self.current_write_offset, e);
                            ()
                        })?;
                }

                let bytes_in_sector = (SECTOR_SIZE - (self.current_write_offset % SECTOR_SIZE)) as usize;
                let chunk_size = core::cmp::min(write_len - written, bytes_in_sector);

                // Tulis ke flash (dijamin 100% kelipatan 4 dan alamat word-aligned)
                self.flash
                    .write(self.current_write_offset, &buf[written..written + chunk_size])
                    .map_err(|e| {
                        println!("\x1b[31m[FLASH ERROR] Write gagal di 0x{:08X}: {:?}\x1b[0m", self.current_write_offset, e);
                        ()
                    })?;

                self.current_write_offset += chunk_size as u32;
                written += chunk_size;
            }

            // Geser sisa 1..3 byte yang belum tertulis ke awal buffer
            let remaining_unwritten = buf_len - write_len;
            for i in 0..remaining_unwritten {
                buf[i] = buf[write_len + i];
            }
            buf_len = remaining_unwritten;
        }

        // Simpan sisa byte untuk digabungkan dengan chunk berikutnya
        if buf_len > 0 {
            self.leftover[..buf_len].copy_from_slice(&buf[..buf_len]);
            self.leftover_len = buf_len;
        }

        Ok(())
    }

    pub fn finalize_and_switch(&mut self) -> Result<(), ()> {
        // Tulis sisa byte terakhir (jika ada) dengan padding 0xFF hingga kelipatan 4
        if self.leftover_len > 0 {
            let mut final_word = [0xFFu8; 4];
            final_word[..self.leftover_len].copy_from_slice(&self.leftover[..self.leftover_len]);
            self.flash.write(self.current_write_offset, &final_word).map_err(|_| ())?;
            self.current_write_offset += 4;
            self.leftover_len = 0;
        }

        println!("OTA: Memperbarui otadata ke Sequence: {}", self.next_seq);

        let mut entry = EspOtaSelectEntry {
            ota_seq: self.next_seq,
            seq_label: [0xFF; 20],
            ota_state: 0,
            crc: 0,
        };

        let entry_bytes: [u8; 28] = unsafe { core::mem::transmute_copy(&entry) };
        entry.crc = esp_crc32(&entry_bytes);

        let final_bytes: [u8; 32] = unsafe { core::mem::transmute(entry) };

        // Bersihkan kedua sektor otadata (0xD000 s/d 0xF000)
        self.flash.erase(OTADATA_OFFSET, OTADATA_OFFSET + SECTOR_SIZE).map_err(|_| ())?;
        self.flash.erase(OTADATA_OFFSET + SECTOR_SIZE, OTADATA_OFFSET + (SECTOR_SIZE * 2)).map_err(|_| ())?;

        // Tulis sequence baru
        self.flash.write(OTADATA_OFFSET, &final_bytes).map_err(|_| ())?;

        println!("OTA: Sukses! Bootloader disetel ke partisi baru.");
        Ok(())
    }
}