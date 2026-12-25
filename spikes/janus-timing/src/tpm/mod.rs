// SPDX-License-Identifier: Apache-2.0

//! What `janus_backend.rs` takes from its parent module in libkrun, and that file.

#[derive(Clone, Copy)]
pub struct Locality(u8);
impl Locality {
    pub fn new(n: u8) -> Option<Self> {
        (n <= 4).then_some(Locality(n))
    }
    pub fn get(self) -> u8 {
        self.0
    }
}
#[allow(dead_code)]
pub trait TpmBackend: Send {
    fn command(&mut self, locality: Locality, command: &[u8]) -> Vec<u8>;
    fn init(&mut self);
    fn snapshot(&self) -> Vec<u8>;
    fn resume(&mut self, snapshot: &[u8]) -> std::io::Result<()>;
}
#[path = "../../../../third_party/libkrun/src/devices/src/tpm/janus_backend.rs"]
pub mod janus_backend;
