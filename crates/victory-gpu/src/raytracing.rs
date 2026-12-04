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

/// Whether a native acceleration structure is a bottom- or top-level DXR AS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeAsKind {
    BottomLevel,
    TopLevel,
}

/// A native host acceleration structure corresponding to one Xbox GPUVA.
pub struct NativeAs {
    /// The Xbox destination address used as the stable lookup key.
    pub console_gpuva: u64,
    /// DXR level; RayQuery binding requires a top-level structure.
    pub kind: NativeAsKind,
    /// True only when every instance/geometry is opaque and can be
    /// automatically committed by RayQuery::Proceed without any-hit logic.
    pub rayquery_opaque: bool,
    /// Host-owned opaque DXR acceleration-structure resource.
    pub resource: ID3D12Resource,
    /// Optional scratch resource retained while builds/updates may reference it.
    pub scratch: Option<ID3D12Resource>,
    /// Pool leases prevent result/scratch allocations from being reused while this AS exists.
    pub result_owner: Option<Arc<NativeDxrBuffer>>,
    pub scratch_owner: Option<Arc<NativeDxrBuffer>>,
    /// BLAS versions referenced by this TLAS. Keeping them here prevents a
    /// later BLAS rebuild from freeing resources an existing TLAS still uses.
    dependencies: Vec<Arc<NativeAs>>,
    /// Host GPU virtual address consumed by the acceleration-structure SRV.
    pub host_gpuva: u64,
    /// GPU descriptor handle for the acceleration-structure SRV.
    pub srv_cpu: D3D12_CPU_DESCRIPTOR_HANDLE,
    pub srv: D3D12_GPU_DESCRIPTOR_HANDLE,
    /// Slot in the process-wide shader-visible AS SRV heap, released when
    /// the last registry/list/TLAS owner drops this entry.
    srv_slot: u32,
    /// State required for a shader to read the acceleration structure.
    pub state: D3D12_RESOURCE_STATES,
    /// Monotonic replacement generation for refits/rebuilds.
    pub generation: u64,
}

unsafe impl Send for NativeAs {}
unsafe impl Sync for NativeAs {}

/// Why a native acceleration structure could not be installed in the registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeAsInsertError {
    NullConsoleGpuva,
    NullHostGpuva,
}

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
    /// Returns the previous mapping when replacing one. The outer `Result`
    /// reports whether a valid nonzero mapping was installed; its inner
    /// `Option` is `None` on the first mapping for this destination.
    ///
    /// # Safety
    /// resource must be a live D3D12 acceleration-structure resource of
    /// `kind` in the D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE
    /// state. `rayquery_opaque` must reflect the opacity of all active
    /// instances and geometries. For a top-level structure, dependencies must be
    /// the exact live bottom-level structures whose host GPUVAs were written into
    /// its instances.
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn insert(
        &self,
        console_gpuva: u64,
        kind: NativeAsKind,
        rayquery_opaque: bool,
        resource: ID3D12Resource,
        scratch: Option<ID3D12Resource>,
        result_owner: Option<Arc<NativeDxrBuffer>>,
        scratch_owner: Option<Arc<NativeDxrBuffer>>,
        dependencies: Vec<Arc<NativeAs>>,
        srv_slot: u32,
        srv_cpu: D3D12_CPU_DESCRIPTOR_HANDLE,
        srv: D3D12_GPU_DESCRIPTOR_HANDLE,
    ) -> Result<Option<Arc<NativeAs>>, NativeAsInsertError> {
        if console_gpuva == 0 {
            if let Some(heap) = NATIVE_AS_SRV_HEAP.as_ref() {
                heap.release_slot(srv_slot);
            }
            return Err(NativeAsInsertError::NullConsoleGpuva);
        }
        // SAFETY: required by this method's contract; resource is a live COM object.
        let host_gpuva = unsafe { resource.GetGPUVirtualAddress() };
        if host_gpuva == 0 {
            if let Some(heap) = NATIVE_AS_SRV_HEAP.as_ref() {
                heap.release_slot(srv_slot);
            }
            return Err(NativeAsInsertError::NullHostGpuva);
        }
        let mut entries = self.entries.write().unwrap_or_else(|e| e.into_inner());
        let generation = entries.get(&console_gpuva).map_or(1, |old| old.generation + 1);
        let entry = Arc::new(NativeAs {
            console_gpuva,
            kind,
            rayquery_opaque,
            resource,
            scratch,
            result_owner,
            scratch_owner,
            dependencies,
            host_gpuva,
            srv_cpu,
            srv,
            srv_slot,
            state: D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
            generation,
        });
        let old = entries.insert(console_gpuva, entry);
        self.pending.write().unwrap_or_else(|e| e.into_inner()).remove(&console_gpuva);
        Ok(old)
    }

    /// Find a native acceleration structure by the title's destination GPUVA.
    pub fn get(&self, console_gpuva: u64) -> Option<Arc<NativeAs>> {
        self.entries.read().unwrap_or_else(|e| e.into_inner()).get(&console_gpuva).cloned()
    }

    /// Return a mapping only while it and every BLAS it depends on still
    /// represent the latest completed native build.
    ///
    /// TLAS instances contain host GPUVAs, not references that keep their
    /// BLAS allocations alive. The TLAS entry therefore owns the exact BLAS
    /// generations it was built against, and this check rejects the TLAS
    /// after any of those BLAS destinations is rebuilt, copied, or rehydrated.
    pub fn get_ready(&self, console_gpuva: u64) -> Option<Arc<NativeAs>> {
        self.get_ready_kind(console_gpuva, None, false)
    }

    /// Return a current BLAS mapping, suitable for a TLAS instance.
    pub fn get_ready_blas(&self, console_gpuva: u64) -> Option<Arc<NativeAs>> {
        self.get_ready_kind(console_gpuva, Some(NativeAsKind::BottomLevel), false)
    }

    /// Return a current opaque TLAS mapping suitable for this emitter's RayQuery path.
    /// Non-opaque candidates require CommitNonOpaqueTriangleHit, which it does not emit.
    pub fn get_ready_tlas(&self, console_gpuva: u64) -> Option<Arc<NativeAs>> {
        self.get_ready_kind(console_gpuva, Some(NativeAsKind::TopLevel), true)
    }

    /// Run the root-binding operation while the registry read locks prevent
    /// this opaque TLAS or any of its BLAS dependencies from being invalidated.
    /// The closure must only record bindings; it must not call back into this
    /// registry or attempt to build/remove acceleration structures.
    pub fn with_ready_tlas<R>(
        &self,
        console_gpuva: u64,
        bind: impl FnOnce(&Arc<NativeAs>) -> R,
    ) -> Option<R> {
        let entries = self.entries.read().unwrap_or_else(|e| e.into_inner());
        let pending = self.pending.read().unwrap_or_else(|e| e.into_inner());
        if pending.contains(&console_gpuva) {
            return None;
        }
        let native = entries.get(&console_gpuva)?;
        if native.kind != NativeAsKind::TopLevel
            || !native.rayquery_opaque
            || native.dependencies.iter().any(|dependency| {
                pending.contains(&dependency.console_gpuva)
                    || !entries
                        .get(&dependency.console_gpuva)
                        .is_some_and(|current| Arc::ptr_eq(current, dependency))
            })
        {
            return None;
        }
        Some(bind(native))
    }

    fn get_ready_kind(
        &self,
        console_gpuva: u64,
        expected_kind: Option<NativeAsKind>,
        require_rayquery_opaque: bool,
    ) -> Option<Arc<NativeAs>> {
        let entries = self.entries.read().unwrap_or_else(|e| e.into_inner());
        let pending = self.pending.read().unwrap_or_else(|e| e.into_inner());
        if pending.contains(&console_gpuva) {
            return None;
        }
        let native = entries.get(&console_gpuva)?;
        if expected_kind.is_some_and(|kind| native.kind != kind)
            || (require_rayquery_opaque && !native.rayquery_opaque)
            || native.dependencies.iter().any(|dependency| {
                pending.contains(&dependency.console_gpuva)
                    || !entries
                        .get(&dependency.console_gpuva)
                        .is_some_and(|current| Arc::ptr_eq(current, dependency))
            })
        {
            return None;
        }
        Some(native.clone())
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

impl Drop for NativeAs {
    fn drop(&mut self) {
        if let Some(heap) = NATIVE_AS_SRV_HEAP.as_ref() {
            heap.release_slot(self.srv_slot);
        }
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
                    crate::host::not_resident(),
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


/// CPU-mapped upload allocation used for translated TLAS instance descriptors.
/// The mapping is established once and remains valid until the resource is dropped.
pub struct NativeInstanceUploadBuffer {
    pub resource: ID3D12Resource,
    pub gpuva: u64,
    pub mapped: *mut u8,
    pub size: u64,
    pub generation: u64,
}
unsafe impl Send for NativeInstanceUploadBuffer {}
unsafe impl Sync for NativeInstanceUploadBuffer {}

impl Drop for NativeInstanceUploadBuffer {
    fn drop(&mut self) {
        if !self.mapped.is_null() {
            // SAFETY: this resource was mapped once by allocate_instance_upload_buffer.
            unsafe { self.resource.Unmap(0, None) };
            self.mapped = std::ptr::null_mut();
        }
    }
}

#[derive(Default)]
struct InstanceUploadBuckets {
    ready: HashMap<u64, Vec<Arc<NativeInstanceUploadBuffer>>>,
    generation: u64,
}
static INSTANCE_UPLOADS: LazyLock<std::sync::Mutex<InstanceUploadBuckets>> =
    LazyLock::new(|| std::sync::Mutex::new(InstanceUploadBuckets::default()));

/// Return an upload allocation to its size bucket. The ready-pool's Arc is
/// the only owner allowed when a later recording list may reuse the mapping.
fn retire_instance_upload_buffer(buffer: Arc<NativeInstanceUploadBuffer>) {
    INSTANCE_UPLOADS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .ready
        .entry(buffer.size)
        .or_default()
        .push(buffer);
}

/// Acquire a persistent-mapped upload buffer and keep both its COM resource
/// and Rust owner alive through the recording list's existing fence lifecycle.
fn allocate_instance_upload_buffer(
    title_list: usize,
    size: u64,
) -> Option<Arc<NativeInstanceUploadBuffer>> {
    if title_list == 0 || size == 0 {
        return None;
    }
    let host = crate::host::host()?;
    let bucket = buffer_bucket(size)?;
    let mut pool = INSTANCE_UPLOADS.lock().unwrap_or_else(|e| e.into_inner());
    let reused = pool.ready.get_mut(&bucket).and_then(|items| {
        let index = items.iter().position(|item| Arc::strong_count(item) == 1)?;
        Some(items.swap_remove(index))
    });
    let buffer = if let Some(buffer) = reused {
        buffer
    } else {
        let (resource, mapped) = host.upload_buffer(bucket)?;
        let gpuva = unsafe { resource.GetGPUVirtualAddress() };
        if gpuva == 0 || mapped.is_null() {
            return None;
        }
        pool.generation = pool.generation.wrapping_add(1).max(1);
        Arc::new(NativeInstanceUploadBuffer {
            resource,
            gpuva,
            mapped,
            size: bucket,
            generation: pool.generation,
        })
    };
    drop(pool);

    let list = crate::list::host_list(title_list as crate::object::This)?;
    list.keep_owner(buffer.clone());
    list.keep(&buffer.resource);

    // Keep a pool reference immediately. Once the list releases its owner
    // after its fence, strong_count returns to one and the mapping is reusable.
    retire_instance_upload_buffer(buffer.clone());
    Some(buffer)
}

/// Dedicated shader-visible heap for native acceleration-structure SRVs.
/// A descriptor slot is owned by its NativeAs entry and is recycled only
/// after the registry, TLAS dependencies, and submitted command lists release it.
pub struct NativeAsSrvHeap {
    heap: windows::Win32::Graphics::Direct3D12::ID3D12DescriptorHeap,
    cpu_start: usize,
    gpu_start: u64,
    increment: u32,
    capacity: u32,
    slots: std::sync::Mutex<NativeAsSrvSlots>,
}
unsafe impl Send for NativeAsSrvHeap {}
unsafe impl Sync for NativeAsSrvHeap {}

#[derive(Default)]
struct NativeAsSrvSlots {
    next: u32,
    free: HashSet<u32>,
}

impl NativeAsSrvSlots {
    fn take(&mut self, capacity: u32) -> Option<u32> {
        if let Some(slot) = self.free.iter().next().copied() {
            self.free.remove(&slot);
            return Some(slot);
        }
        if self.next >= capacity {
            return None;
        }
        let slot = self.next;
        self.next += 1;
        Some(slot)
    }

    fn give_back(&mut self, slot: u32, capacity: u32) {
        if slot < self.next && slot < capacity {
            self.free.insert(slot);
        }
    }
}

impl NativeAsSrvHeap {
    fn new() -> Option<Self> {
        use windows::Win32::Graphics::Direct3D12::*;
        let host = crate::host::host()?;
        const CAPACITY: u32 = 16_384;
        let heap = unsafe {
            host.device
                .CreateDescriptorHeap::<ID3D12DescriptorHeap>(&D3D12_DESCRIPTOR_HEAP_DESC {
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
            increment: unsafe { host.device.GetDescriptorHandleIncrementSize(
                D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            ) },
            heap,
            capacity: CAPACITY,
            slots: std::sync::Mutex::new(NativeAsSrvSlots::default()),
        })
    }

    pub fn heap(&self) -> &windows::Win32::Graphics::Direct3D12::ID3D12DescriptorHeap {
        &self.heap
    }

    pub fn create_srv(
        &self,
        resource: &ID3D12Resource,
    ) -> Option<(D3D12_CPU_DESCRIPTOR_HANDLE, D3D12_GPU_DESCRIPTOR_HANDLE, u32)> {
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_UNKNOWN;
        let host = crate::host::host()?;
        let slot = self
            .slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take(self.capacity)?;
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
            host.device.CreateShaderResourceView(None, Some(&desc), cpu);
        }
        Some((cpu, gpu, slot))
    }

    fn release_slot(&self, slot: u32) {
        self.slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .give_back(slot, self.capacity);
    }
}

pub static NATIVE_AS_SRV_HEAP: LazyLock<Option<NativeAsSrvHeap>> =
    LazyLock::new(NativeAsSrvHeap::new);

#[cfg(test)]
mod srv_slot_tests {
    use super::NativeAsSrvSlots;

    #[test]
    fn released_slots_are_reused_without_growing_the_heap() {
        let mut slots = NativeAsSrvSlots::default();
        assert_eq!(slots.take(2), Some(0));
        assert_eq!(slots.take(2), Some(1));
        assert_eq!(slots.take(2), None);
        slots.give_back(0, 2);
        assert_eq!(slots.take(2), Some(0));
        assert_eq!(slots.take(2), None);
    }

    #[test]
    fn invalid_or_duplicate_returns_do_not_expand_slot_range() {
        let mut slots = NativeAsSrvSlots::default();
        assert_eq!(slots.take(1), Some(0));
        slots.give_back(1, 1);
        slots.give_back(0, 1);
        slots.give_back(0, 1);
        assert_eq!(slots.take(1), Some(0));
        assert_eq!(slots.take(1), None);
    }
}

pub fn create_native_as_srv(
    resource: &ID3D12Resource,
) -> Option<(D3D12_CPU_DESCRIPTOR_HANDLE, D3D12_GPU_DESCRIPTOR_HANDLE, u32)> {
    NATIVE_AS_SRV_HEAP.as_ref()?.create_srv(resource)
}

/// Process-wide registry shared by builder interception and shader binding.
pub static NATIVE_AS: LazyLock<NativeAsRegistry> = LazyLock::new(NativeAsRegistry::default);

/// Look up a console acceleration-structure address for shader binding.
pub fn lookup(console_gpuva: u64) -> Option<Arc<NativeAs>> {
    NATIVE_AS.get_ready(console_gpuva)
}

#[cfg(test)]
mod tests {
    use super::{native_build_flags, NativeAsRegistry};

    #[test]
    fn destinations_are_pending_until_a_native_structure_is_installed_or_removed() {
        let registry = NativeAsRegistry::default();
        registry.note_destination(0x1234);
        assert!(registry.is_pending(0x1234));
        assert!(!registry.is_pending(0));
        assert!(registry.remove(0x1234).is_none());
        assert!(!registry.is_pending(0x1234));
    }

    #[test]
    fn console_refit_requests_are_rebuilt_as_fresh_native_structures() {
        assert_eq!(native_build_flags(0x20 | 0x05), 0x05);
        assert_eq!(native_build_flags(0x20 | 0x1f), 0x1f);
    }
}

#[cfg(windows)]
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub enum TriangleBlasFallback { UnsupportedBuild,InvalidGeometry,UnsupportedFormat,UnmappedBuffer,AllocationFailed,DxrUnavailable }

/// Xbox's PERFORM_UPDATE bit selects an update operation; the native mirror
/// rebuilds from the complete geometry/instance descriptions supplied with
/// that call. Only the five D3D12 build flags are forwarded to DXR.
#[cfg(windows)]
const fn native_build_flags(console_flags: u32) -> u32 {
    console_flags & 0x1f
}

/// Whether every geometry in a BLAS is automatically committable by RayQuery.
#[cfg(windows)]
fn rayquery_opaque_for_geometries(flags: impl IntoIterator<Item = u32>) -> bool {
    flags.into_iter().all(|flags| flags & 0x1 != 0)
}

/// Resolve per-instance opacity overrides. None means the flags are not
/// supported by this DXR 1.1 mirror or are mutually contradictory.
#[cfg(windows)]
fn rayquery_opaque_for_instance(blas_opaque: bool, flags: u32) -> Option<bool> {
    if flags & !0x0f != 0 {
        return None;
    }
    let force_opaque = flags & 0x4 != 0;
    let force_non_opaque = flags & 0x8 != 0;
    if force_opaque && force_non_opaque {
        return None;
    }
    Some(if force_opaque {
        true
    } else if force_non_opaque {
        false
    } else {
        blas_opaque
    })
}
#[cfg(windows)]
#[repr(C)]
#[derive(Clone,Copy,Default)]
struct ConsoleTriangleGeometry { kind:u32,flags:u32,transform:u64,index_format:u32,vertex_format:u32,index_count:u32,vertex_count:u32,index_buffer:u64,vertex_start:u64,vertex_stride:u64 }
#[cfg(windows)]
/// Translate and record a native top-level acceleration structure build.
/// Console instance records are copied into a persistent upload allocation
/// after every referenced console BLAS has been resolved to a native owner.
#[cfg(windows)]
pub fn try_build_tlas(
    title_list: usize,
    destination: u64,
    build_flags: u32,
    layout: u32,
    instance_descriptions: u64,
    instance_count: u32,
) -> Result<(), TriangleBlasFallback> {
    use std::mem::ManuallyDrop;
    use windows::Win32::Graphics::Direct3D12::*;

    const MAX_INSTANCES: u32 = 1 << 20;
    const INSTANCE_BYTES: usize = size_of::<D3D12_RAYTRACING_INSTANCE_DESC>();

    if title_list == 0
        || destination == 0
        || instance_count > MAX_INSTANCES
        || build_flags & !0x3f != 0
        || (instance_count != 0 && instance_descriptions == 0)
    {
        return Err(TriangleBlasFallback::UnsupportedBuild);
    }

    let host = crate::host::host().ok_or(TriangleBlasFallback::DxrUnavailable)?;
    let device = host
        .dxr_device
        .as_ref()
        .filter(|_| host.native_dxr_11)
        .ok_or(TriangleBlasFallback::DxrUnavailable)?;
    let command_list =
        crate::list::native_command_list4(title_list).ok_or(TriangleBlasFallback::DxrUnavailable)?;

    let mut instances = Vec::with_capacity(instance_count as usize);
    match layout {
        0 => {
            let byte_count = (instance_count as usize)
                .checked_mul(INSTANCE_BYTES)
                .ok_or(TriangleBlasFallback::InvalidGeometry)?;
            let mut bytes = vec![0u8; byte_count];
            if byte_count != 0
                && !crate::host::read_into(instance_descriptions as *const u8, &mut bytes)
            {
                return Err(TriangleBlasFallback::InvalidGeometry);
            }
            for bytes in bytes.chunks_exact(INSTANCE_BYTES) {
                instances.push(unsafe {
                    std::ptr::read_unaligned(
                        bytes.as_ptr().cast::<D3D12_RAYTRACING_INSTANCE_DESC>(),
                    )
                });
            }
        }
        1 => {
            let pointer_bytes = (instance_count as usize)
                .checked_mul(size_of::<u64>())
                .ok_or(TriangleBlasFallback::InvalidGeometry)?;
            let mut pointers = vec![0u8; pointer_bytes];
            if pointer_bytes != 0
                && !crate::host::read_into(instance_descriptions as *const u8, &mut pointers)
            {
                return Err(TriangleBlasFallback::InvalidGeometry);
            }
            for pointer in pointers.chunks_exact(size_of::<u64>()) {
                let address = u64::from_ne_bytes(
                    pointer
                        .try_into()
                        .map_err(|_| TriangleBlasFallback::InvalidGeometry)?,
                );
                if address == 0 {
                    return Err(TriangleBlasFallback::InvalidGeometry);
                }
                let mut bytes = [0u8; INSTANCE_BYTES];
                if !crate::host::read_into(address as *const u8, &mut bytes) {
                    return Err(TriangleBlasFallback::InvalidGeometry);
                }
                instances.push(unsafe {
                    std::ptr::read_unaligned(
                        bytes.as_ptr().cast::<D3D12_RAYTRACING_INSTANCE_DESC>(),
                    )
                });
            }
        }
        _ => return Err(TriangleBlasFallback::UnsupportedBuild),
    }

    // Resolve every non-null console BLAS before allocating or registering a
    // TLAS. Holding these Arcs also prevents their result buffers being reused.
    // A null BLAS can never produce a hit. Omit it only when the instance
    // mask is zero; an active instance with no BLAS is not mirrorable.
    if instances
        .iter()
        .any(|instance| instance.AccelerationStructure == 0 && (instance._bitfield1 >> 24) != 0)
    {
        return Err(TriangleBlasFallback::UnmappedBuffer);
    }
    instances.retain(|instance| instance.AccelerationStructure != 0);

    let list_owner = crate::list::host_list(title_list as crate::object::This)
        .ok_or(TriangleBlasFallback::DxrUnavailable)?;
    let mut blas_owners = Vec::new();
    let mut rayquery_opaque = true;
    for instance in &mut instances {
        let blas = NATIVE_AS
            .get_ready_blas(instance.AccelerationStructure)
            .ok_or(TriangleBlasFallback::UnmappedBuffer)?;
        // D3D12 instance flags: FORCE_OPAQUE=0x4, FORCE_NON_OPAQUE=0x8.
        // RayQuery::Proceed auto-commits only opaque triangles; without an
        // any-hit candidate handler, every reachable instance must be opaque.
        // This mirror does not build or interpret opacity micromaps.
        let instance_opaque = rayquery_opaque_for_instance(
            blas.rayquery_opaque,
            (instance._bitfield2 >> 24) as u32,
        )
        .ok_or(TriangleBlasFallback::UnsupportedBuild)?;
        if (instance._bitfield1 >> 24) != 0 {
            rayquery_opaque &= instance_opaque;
        }
        instance.AccelerationStructure = blas.host_gpuva;
        list_owner.keep_owner(blas.clone());
        list_owner.keep(&blas.resource);
        blas_owners.push(blas);
    }

    // Even an empty TLAS gets a valid, aligned upload GPUVA. No instance bytes
    // are read or copied when NumDescs is zero.
    let upload_size = (instances.len().max(1) as u64)
        .checked_mul(INSTANCE_BYTES as u64)
        .ok_or(TriangleBlasFallback::AllocationFailed)?;
    let upload = allocate_instance_upload_buffer(title_list, upload_size)
        .ok_or(TriangleBlasFallback::AllocationFailed)?;
    if !instances.is_empty() {
        // SAFETY: the pool allocation is persistently mapped for at least
        // instances.len() * INSTANCE_BYTES bytes and this list owns its Arc.
        unsafe {
            std::ptr::copy_nonoverlapping(
                instances.as_ptr().cast::<u8>(),
                upload.mapped,
                instances.len() * INSTANCE_BYTES,
            );
        }
    }

    let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
        Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL,
        Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS(
            native_build_flags(build_flags) as i32,
        ),
        NumDescs: instances.len() as u32,
        DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
        Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
            InstanceDescs: upload.gpuva,
        },
    };
    let mut info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
    // SAFETY: inputs is a valid CPU description; prebuild queries do not
    // dereference the upload GPUVA.
    unsafe { device.GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &mut info) };
    if info.ResultDataMaxSizeInBytes == 0 || info.ScratchDataSizeInBytes == 0 {
        return Err(TriangleBlasFallback::AllocationFailed);
    }

    let result = allocate_dxr_buffer(
        title_list,
        info.ResultDataMaxSizeInBytes,
        D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
    )
    .ok_or(TriangleBlasFallback::AllocationFailed)?;
    let scratch = allocate_dxr_buffer(
        title_list,
        info.ScratchDataSizeInBytes.max(info.UpdateScratchDataSizeInBytes),
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
    )
    .ok_or(TriangleBlasFallback::AllocationFailed)?;

    let desc = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
        DestAccelerationStructureData: result.gpuva,
        Inputs: inputs,
        SourceAccelerationStructureData: 0,
        ScratchAccelerationStructureData: scratch.gpuva,
    };
    // SAFETY: command list is open, all referenced resources are retained by
    // the list, and the descriptor upload remains mapped and alive.
    unsafe {
        command_list.BuildRaytracingAccelerationStructure(&desc, None);
        let barrier = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                UAV: ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                    pResource: ManuallyDrop::new(Some(result.resource.clone())),
                }),
            },
        };
        command_list.ResourceBarrier(&[barrier]);
    }

    let (cpu, gpu, srv_slot) = create_native_as_srv(&result.resource)
        .ok_or(TriangleBlasFallback::AllocationFailed)?;
    // The TLAS owns the exact BLAS generations it was built against. Keep
    // the list references as well until this command list has completed.
    let _replaced = unsafe {
        NATIVE_AS.insert(
            destination,
            NativeAsKind::TopLevel,
            rayquery_opaque,
            result.resource.clone(),
            Some(scratch.resource.clone()),
            Some(result),
            Some(scratch),
            blas_owners,
            srv_slot,
            cpu,
            gpu,
        )
    }
    .map_err(|_| TriangleBlasFallback::AllocationFailed)?;
    Ok(())
}

pub fn try_build_triangle_blas(title_list:usize,destination:u64,build_flags:u32,layout:u32,geometry_descriptions:u64,geometry_count:u32)->Result<(),TriangleBlasFallback>{
 use std::mem::ManuallyDrop;
 use windows::Win32::Graphics::Direct3D12::*;
 use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R16_UINT,DXGI_FORMAT_R32G32B32_FLOAT,DXGI_FORMAT_R32_UINT,DXGI_FORMAT_UNKNOWN};
 if title_list==0||destination==0||geometry_descriptions==0||geometry_count==0||geometry_count>65536||build_flags&!0x3f!=0{return Err(TriangleBlasFallback::UnsupportedBuild)}
 let host=crate::host::host().ok_or(TriangleBlasFallback::DxrUnavailable)?;
 let device=host.dxr_device.as_ref().filter(|_|host.native_dxr_11).ok_or(TriangleBlasFallback::DxrUnavailable)?;
 let list=crate::list::native_command_list4(title_list).ok_or(TriangleBlasFallback::DxrUnavailable)?;
 let mut raw=Vec::with_capacity(geometry_count as usize);
 if layout==0 {
  let mut bytes=vec![0u8;geometry_count as usize*size_of::<ConsoleTriangleGeometry>()];
  if !crate::host::read_into(geometry_descriptions as *const u8,&mut bytes){return Err(TriangleBlasFallback::InvalidGeometry)}
  for c in bytes.chunks_exact(size_of::<ConsoleTriangleGeometry>()){raw.push(unsafe{std::ptr::read_unaligned(c.as_ptr().cast::<ConsoleTriangleGeometry>())})}
 }else if layout==1{
  let mut pointers=vec![0u8;geometry_count as usize*8];
  if !crate::host::read_into(geometry_descriptions as *const u8,&mut pointers){return Err(TriangleBlasFallback::InvalidGeometry)}
  for c in pointers.chunks_exact(8){let p=u64::from_ne_bytes(c.try_into().unwrap());if p==0{return Err(TriangleBlasFallback::InvalidGeometry)}let mut bytes=[0u8;size_of::<ConsoleTriangleGeometry>()];if !crate::host::read_into(p as *const u8,&mut bytes){return Err(TriangleBlasFallback::InvalidGeometry)}raw.push(unsafe{std::ptr::read_unaligned(bytes.as_ptr().cast::<ConsoleTriangleGeometry>())})}
 }else{return Err(TriangleBlasFallback::UnsupportedBuild)}
 let mut geoms=Vec::with_capacity(raw.len());
 for g in raw{
  if g.kind!=0 || g.vertex_format!=DXGI_FORMAT_R32G32B32_FLOAT.0 as u32 {
   return Err(TriangleBlasFallback::UnsupportedFormat)
  }
  if g.vertex_count<3 || g.vertex_stride<12 || g.vertex_stride>u32::MAX as u64
      || g.vertex_stride%4!=0 || g.vertex_start%4!=0 || g.flags&!0x3!=0 {
   return Err(TriangleBlasFallback::InvalidGeometry)
  }
  let vlen=g.vertex_stride.checked_mul(u64::from(g.vertex_count-1)).and_then(|n|n.checked_add(12)).ok_or(TriangleBlasFallback::InvalidGeometry)?;
  let vertex=crate::resource::resolve_console_buffer(title_list,g.vertex_start,vlen).ok_or(TriangleBlasFallback::UnmappedBuffer)?;
  let (ifmt,iva)=if g.index_format==DXGI_FORMAT_UNKNOWN.0 as u32{if g.index_buffer!=0||g.index_count!=0||g.vertex_count%3!=0{return Err(TriangleBlasFallback::InvalidGeometry)}(DXGI_FORMAT_UNKNOWN,0)}else{
   let w=match g.index_format{x if x==DXGI_FORMAT_R16_UINT.0 as u32=>2u64,x if x==DXGI_FORMAT_R32_UINT.0 as u32=>4u64,_=>return Err(TriangleBlasFallback::UnsupportedFormat)};
   if g.index_buffer==0||g.index_count==0||g.index_count%3!=0||g.index_buffer%w!=0{return Err(TriangleBlasFallback::InvalidGeometry)}
   let n=u64::from(g.index_count).checked_mul(w).ok_or(TriangleBlasFallback::InvalidGeometry)?;
   let i=crate::resource::resolve_console_buffer(title_list,g.index_buffer,n).ok_or(TriangleBlasFallback::UnmappedBuffer)?;
   (if w==2{DXGI_FORMAT_R16_UINT}else{DXGI_FORMAT_R32_UINT},i.gpuva)
  };
  let transform=if g.transform==0{0}else{if g.transform%16!=0{return Err(TriangleBlasFallback::InvalidGeometry)}crate::resource::resolve_console_buffer(title_list,g.transform,48).ok_or(TriangleBlasFallback::UnmappedBuffer)?.gpuva};
  geoms.push(D3D12_RAYTRACING_GEOMETRY_DESC{Type:D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,Flags:D3D12_RAYTRACING_GEOMETRY_FLAGS(g.flags as i32),Anonymous:D3D12_RAYTRACING_GEOMETRY_DESC_0{Triangles:D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC{Transform3x4:transform,IndexFormat:ifmt,VertexFormat:DXGI_FORMAT_R32G32B32_FLOAT,IndexCount:g.index_count,VertexCount:g.vertex_count,IndexBuffer:iva,VertexBuffer:D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE{StartAddress:vertex.gpuva,StrideInBytes:g.vertex_stride}}}});
 }
 let rayquery_opaque=rayquery_opaque_for_geometries(geoms.iter().map(|geometry|geometry.Flags.0 as u32));
 let inputs=D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS{Type:D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL,Flags:D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS(native_build_flags(build_flags) as i32),NumDescs:geoms.len() as u32,DescsLayout:D3D12_ELEMENTS_LAYOUT_ARRAY,Anonymous:D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0{pGeometryDescs:geoms.as_ptr()}};
 let mut info=D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
 unsafe{device.GetRaytracingAccelerationStructurePrebuildInfo(&inputs,&mut info);}
 if info.ResultDataMaxSizeInBytes==0||info.ScratchDataSizeInBytes==0{return Err(TriangleBlasFallback::AllocationFailed)}
 let result=allocate_dxr_buffer(title_list,info.ResultDataMaxSizeInBytes,D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE).ok_or(TriangleBlasFallback::AllocationFailed)?;
 let scratch=allocate_dxr_buffer(title_list,info.ScratchDataSizeInBytes.max(info.UpdateScratchDataSizeInBytes),D3D12_RESOURCE_STATE_UNORDERED_ACCESS).ok_or(TriangleBlasFallback::AllocationFailed)?;
 let desc=D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC{DestAccelerationStructureData:result.gpuva,Inputs:inputs,SourceAccelerationStructureData:0,ScratchAccelerationStructureData:scratch.gpuva};
 unsafe{list.BuildRaytracingAccelerationStructure(&desc,None);let barrier=D3D12_RESOURCE_BARRIER{Type:D3D12_RESOURCE_BARRIER_TYPE_UAV,Flags:D3D12_RESOURCE_BARRIER_FLAG_NONE,Anonymous:D3D12_RESOURCE_BARRIER_0{UAV:ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER{pResource:ManuallyDrop::new(Some(result.resource.clone()))})}};list.ResourceBarrier(&[barrier]);}
 let (cpu,gpu,srv_slot)=create_native_as_srv(&result.resource).ok_or(TriangleBlasFallback::AllocationFailed)?;
 // A first insertion has no previous mapping; only an invalid GPUVA
 // makes registration fail.
 let _replaced=unsafe{NATIVE_AS.insert(destination,NativeAsKind::BottomLevel,rayquery_opaque,result.resource.clone(),Some(scratch.resource.clone()),Some(result),Some(scratch),Vec::new(),srv_slot,cpu,gpu)}
  .map_err(|_|TriangleBlasFallback::AllocationFailed)?;
 Ok(())
}


#[cfg(all(test, windows))]
mod ray_query_hardware_smoke {
    use super::{ConsoleTriangleGeometry, NativeAsKind, NATIVE_AS, try_build_tlas, try_build_triangle_blas};
    use std::sync::atomic::{AtomicU64, Ordering};
    use windows::core::Interface;
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;

    static NEXT_CONSOLE_AS: AtomicU64 = AtomicU64::new(0x7a00_0000_0000);

    fn buffer_desc(bytes: u64, flags: D3D12_RESOURCE_FLAGS) -> D3D12_RESOURCE_DESC {
        D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: bytes,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: flags,
            ..Default::default()
        }
    }

    fn transition(
        resource: &ID3D12Resource,
        before: D3D12_RESOURCE_STATES,
        after: D3D12_RESOURCE_STATES,
    ) -> D3D12_RESOURCE_BARRIER {
        D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    pResource: unsafe { std::mem::transmute_copy(resource) },
                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    StateBefore: before,
                    StateAfter: after,
                }),
            },
        }
    }

    #[test]
    fn rayquery_opacity_gate_respects_geometry_and_instance_overrides() {
        assert!(super::rayquery_opaque_for_geometries([0x1, 0x3]));
        assert!(!super::rayquery_opaque_for_geometries([0x1, 0x0]));
        assert_eq!(super::rayquery_opaque_for_instance(true, 0), Some(true));
        assert_eq!(super::rayquery_opaque_for_instance(false, 0x4), Some(true));
        assert_eq!(super::rayquery_opaque_for_instance(true, 0x8), Some(false));
        assert_eq!(super::rayquery_opaque_for_instance(false, 0), Some(false));
        assert_eq!(super::rayquery_opaque_for_instance(true, 0x10), None);
        assert_eq!(super::rayquery_opaque_for_instance(true, 0x0c), None);
    }

    #[test]
    fn native_blas_tlas_ray_query_hits_triangle_on_dxr_11_hardware() {
        let Some(host) = crate::host::host() else {
            eprintln!("no D3D12 host device; DXR smoke test skipped");
            return;
        };
        if !host.native_dxr_11 || host.dxr_device.is_none() {
            eprintln!("adapter has no DXR 1.1; RayQuery smoke test skipped");
            return;
        }

        let title_list = crate::list::test_title_list()
            .expect("DXR 1.1 host should create a test command list");
        let vertex_bytes: [f32; 9] = [
            -1.0, -1.0, 5.0,
             1.0, -1.0, 5.0,
             0.0,  1.0, 5.0,
        ];
        let (vertex_resource, vertex_gpuva) =
            crate::resource::test_buffer_with_data(bytemuckless_bytes(&vertex_bytes));
        crate::shadow::register(
            vertex_resource as usize,
            vertex_gpuva,
            std::mem::size_of_val(&vertex_bytes) as u64,
        );

        let blas_console = NEXT_CONSOLE_AS.fetch_add(0x1000, Ordering::Relaxed);
        let tlas_console = NEXT_CONSOLE_AS.fetch_add(0x1000, Ordering::Relaxed);
        let geometry = ConsoleTriangleGeometry {
            kind: 0,
            flags: 1,
            transform: 0,
            index_format: 0,
            vertex_format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32G32B32_FLOAT.0 as u32,
            index_count: 0,
            vertex_count: 3,
            index_buffer: 0,
            vertex_start: vertex_gpuva,
            vertex_stride: 12,
        };
        try_build_triangle_blas(
            title_list.address(),
            blas_console,
            0,
            0,
            std::ptr::from_ref(&geometry) as u64,
            1,
        )
        .expect("native triangle BLAS build should be accepted");
        let first_generation = {
            let first_blas = NATIVE_AS.get_ready_blas(blas_console).unwrap();
            assert_eq!(first_blas.kind, NativeAsKind::BottomLevel);
            assert!(first_blas.rayquery_opaque);
            assert!(NATIVE_AS.get_ready_tlas(blas_console).is_none());
            first_blas.generation
        };
        // Xbox PERFORM_UPDATE is mirrored as a fresh native build from the
        // supplied geometry. This avoids depending on an opaque console
        // source-AS allocation or reusing stale native geometry.
        try_build_triangle_blas(
            title_list.address(),
            blas_console,
            0x20,
            0,
            std::ptr::from_ref(&geometry) as u64,
            1,
        )
        .expect("native triangle BLAS refit should rebuild from its geometry");
        assert!(
            NATIVE_AS.get_ready_blas(blas_console).unwrap().generation > first_generation,
            "refit must replace the previous native BLAS generation"
        );

        // D3D12 instance descriptor: identity 3x4 transform, mask 0xff,
        // zero instance contribution/flags, and the console BLAS address.
        let mut instance = [0u8; 64];
        let transform = [
            1.0f32, 0.0, 0.0, 0.0,
            0.0, 1.0, 0.0, 0.0,
            0.0, 0.0, 1.0, 0.0,
        ];
        // SAFETY: the byte array has the 48-byte transform prefix and the
        // source array contains exactly 12 floats.
        unsafe {
            std::ptr::copy_nonoverlapping(
                transform.as_ptr().cast::<u8>(),
                instance.as_mut_ptr(),
                48,
            );
        }
        instance[48..52].copy_from_slice(&0xff00_0000u32.to_ne_bytes());
        instance[52..56].copy_from_slice(&0u32.to_ne_bytes());
        instance[56..64].copy_from_slice(&blas_console.to_ne_bytes());
        try_build_tlas(
            title_list.address(),
            tlas_console,
            0,
            0,
            instance.as_ptr() as u64,
            1,
        )
        .expect("native TLAS build should resolve and retain its BLAS");

        title_list.host().close();
        host.execute(&[title_list.host()]);
        let native_tlas = NATIVE_AS
            .get_ready_tlas(tlas_console)
            .expect("completed TLAS should be ready for RayQuery");
        assert_eq!(native_tlas.kind, NativeAsKind::TopLevel);
        assert!(native_tlas.rayquery_opaque);

        let mut shader = victory_shader::emit::ray_query_smoke_shader();
        assert_eq!(
            shader.root_rtases,
            [victory_shader::emit::RootRtAs { slot: 0, table_offset_dwords: 0 }]
        );
        assert_eq!(shader.root_uavs, [0]);
        // Validation signs the DXIL container in place. Use the validated
        // bytes for PSO creation rather than validating and discarding a copy.
        if let Ok(mut validator) = victory_shader::emit::validator::Validator::load(
            victory_shader::emit::validator::Validator::default_path().as_deref(),
        ) {
            validator
                .validate(&mut shader.dxil)
                .expect("DXIL validator rejected the RayQuery smoke shader");
        }
        let shader_host = victory_shader::emit::host::Host {
            device: host.device.clone(),
        };
        let (root, pso) = shader_host
            .compute_pipeline(&shader)
            .unwrap_or_else(|e| panic!("RayQuery cs_6_5 pipeline creation failed: {e}"));

        // Parameter zero is the stage's user-data root constants (one
        // placeholder dword even when unused); views follow sorted by
        // (register, kind): u0 is parameter one and t0 (RTAS) is parameter two.
        let heap = unsafe {
            host.device
                .CreateDescriptorHeap::<ID3D12DescriptorHeap>(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 1,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    ..Default::default()
                })
                .expect("shader-visible descriptor heap")
        };
        let cpu_start = unsafe { heap.GetCPUDescriptorHandleForHeapStart() };
        let gpu_start = unsafe { heap.GetGPUDescriptorHandleForHeapStart() };
        let rtas_cpu = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cpu_start.ptr };
        unsafe {
            host.device.CopyDescriptorsSimple(
                1,
                rtas_cpu,
                native_tlas.srv_cpu,
                D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            );
        }

        let output: ID3D12Resource = unsafe {
            let mut made: Option<ID3D12Resource> = None;
            host.device
                .CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES {
                        Type: D3D12_HEAP_TYPE_DEFAULT,
                        ..Default::default()
                    },
                    D3D12_HEAP_FLAG_NONE,
                    &buffer_desc(28, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS),
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    None,
                    &mut made,
                )
                .expect("RayQuery output UAV");
            made.expect("output resource")
        };
        let readback: ID3D12Resource = unsafe {
            let mut made: Option<ID3D12Resource> = None;
            host.device
                .CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES {
                        Type: D3D12_HEAP_TYPE_READBACK,
                        ..Default::default()
                    },
                    D3D12_HEAP_FLAG_NONE,
                    &buffer_desc(28, D3D12_RESOURCE_FLAG_NONE),
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut made,
                )
                .expect("RayQuery readback buffer");
            made.expect("readback resource")
        };

        unsafe {
            let queue: ID3D12CommandQueue = host.device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                ..Default::default()
            }).expect("RayQuery command queue");
            let allocator: ID3D12CommandAllocator = host.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                .expect("RayQuery command allocator");
            let list: ID3D12GraphicsCommandList = host.device.CreateCommandList(
                0,
                D3D12_COMMAND_LIST_TYPE_DIRECT,
                &allocator,
                Some(&pso),
            ).expect("RayQuery command list");
            list.SetDescriptorHeaps(&[Some(heap.clone())]);
            list.SetComputeRootSignature(&root);
            list.SetComputeRoot32BitConstant(0, 0, 0);
            list.SetComputeRootUnorderedAccessView(1, output.GetGPUVirtualAddress());
            list.SetComputeRootDescriptorTable(2, gpu_start);
            list.Dispatch(1, 1, 1);
            let barrier = transition(
                &output,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            );
            list.ResourceBarrier(&[barrier]);
            list.CopyBufferRegion(&readback, 0, &output, 0, 28);
            list.Close().expect("close RayQuery list");
            queue.ExecuteCommandLists(&[Some(list.cast().expect("command-list interface"))]);
            let fence: ID3D12Fence = host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE)
                .expect("RayQuery fence");
            queue.Signal(&fence, 1).expect("signal RayQuery fence");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while fence.GetCompletedValue() < 1 {
                if let Err(error) = host.device.GetDeviceRemovedReason() {
                    panic!("device removed during RayQuery smoke test: {error}");
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "RayQuery GPU submission did not complete within 30 seconds",
                );
                std::thread::yield_now();
            }
            let mut mapped = std::ptr::null_mut();
            readback.Map(0, None, Some(&mut mapped)).expect("map RayQuery readback");
            let values = std::slice::from_raw_parts(mapped.cast::<u32>(), 7).to_vec();
            readback.Unmap(0, None);

            assert_eq!(values[0], 1, "expected committed triangle hit; result={values:x?}");
            let t = f32::from_bits(values[1]);
            let u = f32::from_bits(values[2]);
            let v = f32::from_bits(values[3]);
            assert!((t - 5.0).abs() < 0.01, "expected t=5, got {t}; result={values:x?}");
            assert!((u - 0.25).abs() < 0.01, "expected barycentric u=0.25, got {u}; result={values:x?}");
            assert!((v - 0.5).abs() < 0.01, "expected barycentric v=0.5, got {v}; result={values:x?}");
            assert_eq!(values[4], 0, "expected committed instance index 0; result={values:x?}");
            assert_eq!(values[5], 0, "expected committed geometry index 0; result={values:x?}");
            assert_eq!(values[6], 0, "expected committed primitive index 0; result={values:x?}");
        }

        NATIVE_AS.remove(tlas_console);
        NATIVE_AS.remove(blas_console);
        crate::shadow::unregister(vertex_resource as usize, vertex_gpuva);
    }

    fn bytemuckless_bytes<T>(value: &T) -> &[u8] {
        // SAFETY: the returned slice borrows value and has its exact object size.
        unsafe {
            std::slice::from_raw_parts(
                std::ptr::from_ref(value).cast::<u8>(),
                std::mem::size_of::<T>(),
            )
        }
    }
}
