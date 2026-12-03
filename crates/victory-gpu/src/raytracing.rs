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
    D3D12_CPU_DESCRIPTOR_HANDLE, D3D12_RESOURCE_STATES, ID3D12Resource,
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
    /// Pool leases prevent result/scratch allocations from being reused while this AS exists.
    pub result_owner: Option<Arc<NativeDxrBuffer>>,
    pub scratch_owner: Option<Arc<NativeDxrBuffer>>,
    /// Host GPU virtual address consumed by the acceleration-structure SRV.
    pub host_gpuva: u64,
    /// GPU descriptor handle for the acceleration-structure SRV.
    pub srv_cpu: D3D12_CPU_DESCRIPTOR_HANDLE,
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
        result_owner: Option<Arc<NativeDxrBuffer>>,
        scratch_owner: Option<Arc<NativeDxrBuffer>>,
        srv_cpu: D3D12_CPU_DESCRIPTOR_HANDLE,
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
            result_owner,
            scratch_owner,
            host_gpuva,
            srv_cpu,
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

/// A native DXR buffer allocation. The list that records its use retains
/// an Arc until that list is recycled after its submission fence completes.
pub struct NativeDxrBuffer {
    pub resource: ID3D12Resource,
    pub gpuva: u64,
    pub size: u64,
    pub state: D3D12_RESOURCE_STATES,
    pub generation: u64,
}
unsafe impl Send for NativeDxrBuffer {}
unsafe impl Sync for NativeDxrBuffer {}

#[derive(Default)]
struct BufferBuckets {
    ready: HashMap<(u64, i32), Vec<Arc<NativeDxrBuffer>>>,
    generation: u64,
}
static BUFFERS: LazyLock<std::sync::Mutex<BufferBuckets>> =
    LazyLock::new(|| std::sync::Mutex::new(BufferBuckets::default()));

fn buffer_bucket(size: u64) -> Option<u64> {
    size.max(64 * 1024).checked_next_power_of_two()
}

/// Acquire a size-bucketed default-heap buffer and retain it on the recording
/// list. Reuse is gated by Arc ownership: a submitted list keeps its owner
/// until the existing host fence/recycle path proves the GPU is finished.
pub fn allocate_dxr_buffer(
    title_list: usize,
    size: u64,
    state: D3D12_RESOURCE_STATES,
) -> Option<Arc<NativeDxrBuffer>> {
    use windows::Win32::Graphics::Direct3D12::*;
    if title_list == 0 || size == 0 {
        return None;
    }
    let host = crate::host::host()?;
    if !host.supports_native_dxr_11() {
        return None;
    }
    let bucket = buffer_bucket(size)?;
    let key = (bucket, state.0);
    let mut pool = BUFFERS.lock().unwrap_or_else(|e| e.into_inner());
    let reused = pool.ready.get_mut(&key).and_then(|items| {
        let index = items.iter().position(|item| Arc::strong_count(item) == 1)?;
        Some(items.swap_remove(index))
    });
    let buffer = if let Some(buffer) = reused {
        buffer
    } else {
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: bucket,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let mut made: Option<ID3D12Resource> = None;
        // SAFETY: a valid buffer description on the live host device.
        unsafe {
            host.device
                .CreateCommittedResource(
                    &heap,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    state,
                    None,
                    &mut made,
                )
                .ok()?;
        }
        let resource = made?;
        crate::host::resident(&host.device, &resource).ok()?;
        pool.generation = pool.generation.wrapping_add(1).max(1);
        let generation = pool.generation;
        let gpuva = unsafe { resource.GetGPUVirtualAddress() };
        if gpuva == 0 {
            return None;
        }
        Arc::new(NativeDxrBuffer {
            resource,
            gpuva,
            size: bucket,
            state,
            generation,
        })
    };
    drop(pool);
    let list = crate::list::host_list(title_list as crate::object::This)?;
    list.keep_owner(buffer.clone());
    list.keep(&buffer.resource);
    Some(buffer)
}

/// Return an allocation to its size/state bucket. It is not eligible for
/// reuse until every recording-list and acceleration-structure owner releases it.
pub fn retire_dxr_buffer(buffer: Arc<NativeDxrBuffer>) {
    BUFFERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .ready
        .entry((buffer.size, buffer.state.0))
        .or_default()
        .push(buffer);
}

/// Dedicated shader-visible heap for native acceleration-structure SRVs.
/// Descriptor indices are monotonic: handles are never recycled while any
/// NativeAs generation may still be referenced by a shader submission.
pub struct NativeAsSrvHeap {
    heap: windows::Win32::Graphics::Direct3D12::ID3D12DescriptorHeap,
    cpu_start: usize,
    gpu_start: u64,
    increment: u32,
    capacity: u32,
    next: std::sync::atomic::AtomicU32,
}
unsafe impl Send for NativeAsSrvHeap {}
unsafe impl Sync for NativeAsSrvHeap {}

impl NativeAsSrvHeap {
    fn new() -> Option<Self> {
        use windows::Win32::Graphics::Direct3D12::*;
        let host = crate::host::host()?;
        const CAPACITY: u32 = 16_384;
        let heap = unsafe {
            host.device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: CAPACITY,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    ..Default::default()
                })
                .ok()?
        };
        Some(Self {
            cpu_start: unsafe { heap.GetCPUDescriptorHandleForHeapStart() }.ptr,
            gpu_start: unsafe { heap.GetGPUDescriptorHandleForHeapStart() }.ptr,
            increment: host.device.GetDescriptorHandleIncrementSize(
                D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            ),
            heap,
            capacity: CAPACITY,
            next: std::sync::atomic::AtomicU32::new(0),
        })
    }

    pub fn heap(&self) -> &windows::Win32::Graphics::Direct3D12::ID3D12DescriptorHeap {
        &self.heap
    }

    pub fn create_srv(
        &self,
        resource: &ID3D12Resource,
    ) -> Option<(D3D12_CPU_DESCRIPTOR_HANDLE, D3D12_GPU_DESCRIPTOR_HANDLE)> {
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_UNKNOWN;
        let slot = self.next.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        if slot >= self.capacity {
            self.next.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
            return None;
        }
        let cpu = D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: self.cpu_start + (slot * self.increment) as usize,
        };
        let gpu = D3D12_GPU_DESCRIPTOR_HANDLE {
            ptr: self.gpu_start + u64::from(slot * self.increment),
        };
        let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_UNKNOWN,
            ViewDimension: D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                RaytracingAccelerationStructure: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_SRV {
                    Location: unsafe { resource.GetGPUVirtualAddress() },
                },
            },
        };
        // SAFETY: unique live heap slot; the view references a live AS resource.
        unsafe {
            crate::host::host()?
                .device
                .CreateShaderResourceView(None, Some(&desc), cpu);
        }
        Some((cpu, gpu))
    }
}

pub static NATIVE_AS_SRV_HEAP: LazyLock<Option<NativeAsSrvHeap>> =
    LazyLock::new(NativeAsSrvHeap::new);

pub fn create_native_as_srv(
    resource: &ID3D12Resource,
) -> Option<(D3D12_CPU_DESCRIPTOR_HANDLE, D3D12_GPU_DESCRIPTOR_HANDLE)> {
    NATIVE_AS_SRV_HEAP.as_ref()?.create_srv(resource)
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
