use crate::Sample;
use alloc::vec;
use alloc::vec::Vec;

/// Fixed blocks of loop memory with a free list. Each block is planar: `channels` runs of
/// `frames` samples.
pub struct Pool {
    data: Vec<Sample>,
    free: Vec<u32>,
    pub frames: usize,
    pub channels: usize,
}

impl Pool {
    pub fn new(blocks: usize, frames: usize, channels: usize) -> Self {
        Pool {
            data: vec![Sample::default(); blocks * frames * channels],
            free: (0..blocks as u32).rev().collect(),
            frames,
            channels,
        }
    }

    pub fn alloc(&mut self) -> Option<u32> {
        let b = self.free.pop()?;
        let n = self.frames * self.channels;
        self.data[b as usize * n..][..n].fill(Sample::default());
        Some(b)
    }

    pub fn release(&mut self, b: u32) {
        self.free.push(b); // capacity == block count, never reallocates
    }

    pub fn chan(&self, b: u32, ch: usize) -> &[Sample] {
        let i = (b as usize * self.channels + ch) * self.frames;
        &self.data[i..i + self.frames]
    }

    pub fn chan_mut(&mut self, b: u32, ch: usize) -> &mut [Sample] {
        let i = (b as usize * self.channels + ch) * self.frames;
        &mut self.data[i..i + self.frames]
    }
}
