//! Native DXR acceleration-structure ownership and console-GPUVA lookup.
//!
//! This module lives at the GPU boundary because shader binding is implemented
//! by victory-gpu, while victory-hle depends on victory-gpu. victory-hle
//! re-exports the registry as its native_as module; the dependency direction
//! therefore remains acyclic.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, RwLock};

use windows::Win32::Graphics::Direct3D12::{
    D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE, D3D12_GPU_DESCRIPTOR_HANDLE,
    D3D12_RESOURCE_STATES, ID3D12Resource,
};

/// A native host acceleration structure corresponding to one Xbox GPUVA.
#[derive(Clone)]
pub struct NativeAs {
    /// The Xbox destination address used as the stable lookup key.
    pub console_gpuva: u64,
    /// Host-owned opaque DXR acceleration-structure resource.
    pub resource: ID3D12Resource,
    /// Optional scratch resource retained while builds/updates may reference it.
    pub scratch: Option<ID3D12Resource>,
    /// Host GPU virtual address consumed by the acceleration-structure SRV.
    pub host_gpuva: u64,
    /// GPU descriptor handle for the acceleration-structure SRV.
    pub srv: D3D12_GPU_DESCRIPTOR_HANDLE,
    /// State required for a shader to read the acceleration structure.
    pub state: D3D12_RESOURCE_STATES,
    /// Monotonic replacement generation for refits/rebuilds.
    pub generation: u64,
}

unsafe impl Send for NativeAs {}
unsafe impl Sync for NativeAs {}

/// Concurrent mapping from console acceleration-structure addresses to DXR.
#[derive(Default)]
pub struct NativeAsRegistry {
    entries: RwLock<HashMap<u64, Arc<NativeAs>>>,
    pending: RwLock<HashSet<u64>>,
}

impl NativeAsRegistry {
    /// Record a destination observed at the Xbox builder boundary.
    pub fn note_destination(&self, console_gpuva: u64) {
        if console_gpuva != 0 {
            self.pending.write().unwrap_or_else(|e| e.into_inner()).insert(console_gpuva);
        }
    }

    /// Install or replace the native resource for a console acceleration structure.
    ///
    /// # Safety
    /// resource must be a live D3D12 acceleration-structure resource in the
    /// D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE state.
    pub unsafe fn insert(
        &self,
        console_gpuva: u64,
        resource: ID3D12Resource,
        scratch: Option<ID3D12Resource>,
        srv: D3D12_GPU_DESCRIPTOR_HANDLE,
    ) -> Option<Arc<NativeAs>> {
        if console_gpuva == 0 {
            return None;
        }
        // SAFETY: required by this method's contract; resource is a live COM object.
        let host_gpuva = unsafe { resource.GetGPUVirtualAddress() };
        if host_gpuva == 0 {
            return None;
        }
        let mut entries = self.entries.write().unwrap_or_else(|e| e.into_inner());
        let generation = entries.get(&console_gpuva).map_or(1, |old| old.generation + 1);
        let entry = Arc::new(NativeAs {
            console_gpuva,
            resource,
            scratch,
            host_gpuva,
            srv,
            state: D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
            generation,
        });
        let old = entries.insert(console_gpuva, entry);
        self.pending.write().unwrap_or_else(|e| e.into_inner()).remove(&console_gpuva);
        old
    }

    /// Find a native acceleration structure by the title's destination GPUVA.
    pub fn get(&self, console_gpuva: u64) -> Option<Arc<NativeAs>> {
        self.entries.read().unwrap_or_else(|e| e.into_inner()).get(&console_gpuva).cloned()
    }

    /// Remove an entry when the corresponding Xbox structure is destroyed.
    pub fn remove(&self, console_gpuva: u64) -> Option<Arc<NativeAs>> {
        let removed = self.entries.write().unwrap_or_else(|e| e.into_inner()).remove(&console_gpuva);
        self.pending.write().unwrap_or_else(|e| e.into_inner()).remove(&console_gpuva);
        removed
    }

    /// Whether a destination has been observed but not yet converted.
    pub fn is_pending(&self, console_gpuva: u64) -> bool {
        self.pending.read().unwrap_or_else(|e| e.into_inner()).contains(&console_gpuva)
    }

    pub fn len(&self) -> usize {
        self.entries.read().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Process-wide registry shared by builder interception and shader binding.
pub static NATIVE_AS: LazyLock<NativeAsRegistry> = LazyLock::new(NativeAsRegistry::default);

/// Look up a console acceleration-structure address for shader binding.
pub fn lookup(console_gpuva: u64) -> Option<Arc<NativeAs>> {
    NATIVE_AS.get(console_gpuva)
}

#[cfg(test)]
mod tests {
    use super::NativeAsRegistry;

    #[test]
    fn destinations_are_pending_until_a_native_structure_is_installed_or_removed() {
        let registry = NativeAsRegistry::default();
        registry.note_destination(0x1234);
        assert!(registry.is_pending(0x1234));
        assert!(!registry.is_pending(0));
        assert!(registry.remove(0x1234).is_none());
        assert!(!registry.is_pending(0x1234));
    }
}
