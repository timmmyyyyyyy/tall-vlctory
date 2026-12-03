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

#[cfg(windows)]
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub enum TriangleBlasFallback { UnsupportedBuild,InvalidGeometry,UnsupportedFormat,UnmappedBuffer,AllocationFailed,DxrUnavailable }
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
        || build_flags & 0x20 != 0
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
    let list_owner = crate::list::host_list(title_list as crate::object::This)
        .ok_or(TriangleBlasFallback::DxrUnavailable)?;
    let mut blas_owners = Vec::new();
    for instance in &mut instances {
        if instance.AccelerationStructure == 0 {
            continue;
        }
        let blas = NATIVE_AS
            .get(instance.AccelerationStructure)
            .ok_or(TriangleBlasFallback::UnmappedBuffer)?;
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
            (build_flags & 0x1f) as i32,
        ),
        NumDescs: instance_count,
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

    let (cpu, gpu) = create_native_as_srv(&result.resource)
        .ok_or(TriangleBlasFallback::AllocationFailed)?;
    // Keep the referenced owners live through the end of this recording; the
    // vector makes the ownership intent explicit in addition to HostList's Arc set.
    let _retained_blas_owners = blas_owners;
    unsafe {
        NATIVE_AS
            .insert(
                destination,
                result.resource.clone(),
                Some(scratch.resource.clone()),
                Some(result),
                Some(scratch),
                cpu,
                gpu,
            )
            .ok_or(TriangleBlasFallback::AllocationFailed)?;
    }
    Ok(())
}

pub fn try_build_triangle_blas(title_list:usize,destination:u64,build_flags:u32,layout:u32,geometry_descriptions:u64,geometry_count:u32)->Result<(),TriangleBlasFallback>{
 use std::mem::ManuallyDrop;
 use windows::Win32::Graphics::Direct3D12::*;
 use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R16_UINT,DXGI_FORMAT_R32G32B32_FLOAT,DXGI_FORMAT_R32_UINT,DXGI_FORMAT_UNKNOWN};
 if title_list==0||destination==0||geometry_descriptions==0||geometry_count==0||geometry_count>65536||build_flags&0x20!=0{return Err(TriangleBlasFallback::UnsupportedBuild)}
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
  if g.kind!=0||g.vertex_count==0||g.vertex_stride<12||g.vertex_stride>u32::MAX as u64||g.vertex_format!=DXGI_FORMAT_R32G32B32_FLOAT.0 as u32{return Err(TriangleBlasFallback::UnsupportedFormat)}
  let vlen=g.vertex_stride.checked_mul(u64::from(g.vertex_count-1)).and_then(|n|n.checked_add(12)).ok_or(TriangleBlasFallback::InvalidGeometry)?;
  let vertex=crate::resource::resolve_console_buffer(title_list,g.vertex_start,vlen).ok_or(TriangleBlasFallback::UnmappedBuffer)?;
  let (ifmt,iva)=if g.index_format==DXGI_FORMAT_UNKNOWN.0 as u32{if g.index_buffer!=0||g.index_count!=0||g.vertex_count%3!=0{return Err(TriangleBlasFallback::InvalidGeometry)}(DXGI_FORMAT_UNKNOWN,0)}else{
   let w=match g.index_format{x if x==DXGI_FORMAT_R16_UINT.0 as u32=>2u64,x if x==DXGI_FORMAT_R32_UINT.0 as u32=>4u64,_=>return Err(TriangleBlasFallback::UnsupportedFormat)};
   if g.index_buffer==0||g.index_count==0||g.index_count%3!=0{return Err(TriangleBlasFallback::InvalidGeometry)}
   let n=u64::from(g.index_count).checked_mul(w).ok_or(TriangleBlasFallback::InvalidGeometry)?;
   let i=crate::resource::resolve_console_buffer(title_list,g.index_buffer,n).ok_or(TriangleBlasFallback::UnmappedBuffer)?;
   (if w==2{DXGI_FORMAT_R16_UINT}else{DXGI_FORMAT_R32_UINT},i.gpuva)
  };
  let transform=if g.transform==0{0}else{crate::resource::resolve_console_buffer(title_list,g.transform,48).ok_or(TriangleBlasFallback::UnmappedBuffer)?.gpuva};
  geoms.push(D3D12_RAYTRACING_GEOMETRY_DESC{Type:D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,Flags:D3D12_RAYTRACING_GEOMETRY_FLAGS(g.flags as i32),Anonymous:D3D12_RAYTRACING_GEOMETRY_DESC_0{Triangles:D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC{Transform3x4:transform,IndexFormat:ifmt,VertexFormat:DXGI_FORMAT_R32G32B32_FLOAT,IndexCount:g.index_count,VertexCount:g.vertex_count,IndexBuffer:iva,VertexBuffer:D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE{StartAddress:vertex.gpuva,StrideInBytes:g.vertex_stride}}}});
 }
 let inputs=D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS{Type:D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL,Flags:D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS((build_flags&0x1f) as i32),NumDescs:geoms.len() as u32,DescsLayout:D3D12_ELEMENTS_LAYOUT_ARRAY,Anonymous:D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0{pGeometryDescs:geoms.as_ptr()}};
 let mut info=D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
 unsafe{device.GetRaytracingAccelerationStructurePrebuildInfo(&inputs,&mut info);}
 if info.ResultDataMaxSizeInBytes==0||info.ScratchDataSizeInBytes==0{return Err(TriangleBlasFallback::AllocationFailed)}
 let result=allocate_dxr_buffer(title_list,info.ResultDataMaxSizeInBytes,D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE).ok_or(TriangleBlasFallback::AllocationFailed)?;
 let scratch=allocate_dxr_buffer(title_list,info.ScratchDataSizeInBytes.max(info.UpdateScratchDataSizeInBytes),D3D12_RESOURCE_STATE_UNORDERED_ACCESS).ok_or(TriangleBlasFallback::AllocationFailed)?;
 let desc=D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC{DestAccelerationStructureData:result.gpuva,Inputs:inputs,SourceAccelerationStructureData:0,ScratchAccelerationStructureData:scratch.gpuva};
 unsafe{list.BuildRaytracingAccelerationStructure(&desc,None);let barrier=D3D12_RESOURCE_BARRIER{Type:D3D12_RESOURCE_BARRIER_TYPE_UAV,Flags:D3D12_RESOURCE_BARRIER_FLAG_NONE,Anonymous:D3D12_RESOURCE_BARRIER_0{UAV:ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER{pResource:ManuallyDrop::new(Some(result.resource.clone()))})}};list.ResourceBarrier(&[barrier]);}
 let (cpu,gpu)=create_native_as_srv(&result.resource).ok_or(TriangleBlasFallback::AllocationFailed)?;
 unsafe{NATIVE_AS.insert(destination,result.resource.clone(),Some(scratch.resource.clone()),Some(result),Some(scratch),cpu,gpu).ok_or(TriangleBlasFallback::AllocationFailed)?;}
 Ok(())
}


#[cfg(all(test, windows))]
mod ray_query_hardware_tests {
    use super::*;
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::*;

    fn buffer(
        device: &windows::Win32::Graphics::Direct3D12::ID3D12Device,
        size: u64,
        heap_type: D3D12_HEAP_TYPE,
        flags: D3D12_RESOURCE_FLAGS,
        state: D3D12_RESOURCE_STATES,
    ) -> ID3D12Resource {
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: flags,
            ..Default::default()
        };
        let heap = D3D12_HEAP_PROPERTIES {
            Type: heap_type,
            ..Default::default()
        };
        let mut made = None;
        // SAFETY: valid buffer and heap descriptions on the live device.
        unsafe {
            device
                .CreateCommittedResource(
                    &heap,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    state,
                    None,
                    &mut made,
                )
                .expect("create RayQuery test buffer");
        }
        made.expect("D3D12 returned no RayQuery test buffer")
    }

    #[test]
    fn native_builder_blas_tlas_and_sm65_ray_query_hit() {
        let Some(host) = crate::host::host() else {
            eprintln!("skipping native RayQuery smoke test: no D3D12 host device");
            return;
        };
        if !host.native_dxr_11 {
            eprintln!("skipping native RayQuery smoke test: adapter lacks DXR 1.1");
            return;
        }
        let Some(title_list) = crate::list::test_title_list() else {
            eprintln!("skipping native RayQuery smoke test: no host command list");
            return;
        };

        const BLAS_ADDRESS: u64 = 0x1000_0000;
        const TLAS_ADDRESS: u64 = 0x1000_0100;
        let vertices = [
            -1.0f32, -1.0, 1.0,
             1.0, -1.0, 1.0,
             0.0,  1.0, 1.0,
        ];
        let vertex_bytes = unsafe {
            std::slice::from_raw_parts(
                vertices.as_ptr().cast::<u8>(),
                std::mem::size_of_val(&vertices),
            )
        };
        let (_vertex_resource, vertex_start) =
            crate::resource::test_buffer_with_data(vertex_bytes);
        let geometry = ConsoleTriangleGeometry {
            kind: 0,
            flags: 1, // OPAQUE: Proceed completes without shader-side candidate handling.
            transform: 0,
            index_format: DXGI_FORMAT_UNKNOWN.0 as u32,
            vertex_format: DXGI_FORMAT_R32G32B32_FLOAT.0 as u32,
            index_count: 0,
            vertex_count: 3,
            index_buffer: 0,
            vertex_start,
            vertex_stride: 12,
        };
        try_build_triangle_blas(
            title_list.address(),
            BLAS_ADDRESS,
            0,
            0,
            std::ptr::from_ref(&geometry) as u64,
            1,
        )
        .expect("native triangle BLAS build");

        let instance = D3D12_RAYTRACING_INSTANCE_DESC {
            Transform: [
                1.0, 0.0, 0.0, 0.0,
                0.0, 1.0, 0.0, 0.0,
                0.0, 0.0, 1.0, 0.0,
            ],
            _bitfield1: 0xff00_0000, // InstanceID = 0, InstanceMask = 0xff.
            _bitfield2: 0, // InstanceContributionToHitGroupIndex = 0, Flags = 0.
            AccelerationStructure: BLAS_ADDRESS,
        };
        try_build_tlas(
            title_list.address(),
            TLAS_ADDRESS,
            0,
            0,
            std::ptr::from_ref(&instance) as u64,
            1,
        )
        .expect("native TLAS build");
        let tlas = NATIVE_AS.get(TLAS_ADDRESS).expect("registered native TLAS");

        let shader = victory_shader::emit::ray_query_smoke_shader();
        let srv_range = D3D12_DESCRIPTOR_RANGE1 {
            RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
            NumDescriptors: 1,
            BaseShaderRegister: 0,
            RegisterSpace: victory_shader::emit::ROOT_CBV_SPACE,
            Flags: D3D12_DESCRIPTOR_RANGE_FLAG_DESCRIPTORS_VOLATILE
                | D3D12_DESCRIPTOR_RANGE_FLAG_DATA_VOLATILE,
            OffsetInDescriptorsFromTableStart: 0,
        };
        let params = [
            D3D12_ROOT_PARAMETER1 {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                Anonymous: D3D12_ROOT_PARAMETER1_0 {
                    DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE1 {
                        NumDescriptorRanges: 1,
                        pDescriptorRanges: &srv_range,
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
            D3D12_ROOT_PARAMETER1 {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_UAV,
                Anonymous: D3D12_ROOT_PARAMETER1_0 {
                    Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                        ShaderRegister: 0,
                        RegisterSpace: victory_shader::emit::ROOT_CBV_SPACE,
                        Flags: D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE,
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
        ];
        let root_desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
            Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
            Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
                Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                    NumParameters: params.len() as u32,
                    pParameters: params.as_ptr(),
                    NumStaticSamplers: 0,
                    pStaticSamplers: std::ptr::null(),
                    Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
                },
            },
        };
        let mut root_blob = None;
        let mut root_errors = None;
        // SAFETY: root_desc and its parameter/range arrays remain live through serialization.
        unsafe {
            D3D12SerializeVersionedRootSignature(
                &root_desc,
                &mut root_blob,
                Some(&mut root_errors),
            )
            .expect("serialize RayQuery root signature");
        }
        let root_blob = root_blob.expect("serialized RayQuery root signature blob");
        let root_bytes = unsafe {
            std::slice::from_raw_parts(
                root_blob.GetBufferPointer().cast::<u8>(),
                root_blob.GetBufferSize(),
            )
        };
        // SAFETY: root_bytes are the serialized versioned root signature.
        let root = unsafe { host.device.CreateRootSignature(0, root_bytes) }
            .expect("create RayQuery root signature");
        let pso_desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
            // SAFETY: the PSO descriptor borrows this live root signature.
            pRootSignature: unsafe { std::mem::transmute_copy(&root) },
            CS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: shader.dxil.as_ptr().cast(),
                BytecodeLength: shader.dxil.len(),
            },
            ..Default::default()
        };
        // SAFETY: shader bytecode and root signature outlive PSO creation.
        let pso = unsafe { host.device.CreateComputePipelineState(&pso_desc) }
            .expect("create cs_6_5 RayQuery PSO");

        let descriptor_heap = unsafe {
            host.device.CreateDescriptorHeap::<ID3D12DescriptorHeap>(
                &D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 1,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    ..Default::default()
                },
            )
        }
        .expect("create RayQuery descriptor heap");
        let srv_cpu = unsafe { descriptor_heap.GetCPUDescriptorHandleForHeapStart() };
        let srv_gpu = unsafe { descriptor_heap.GetGPUDescriptorHandleForHeapStart() };
        let srv = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_UNKNOWN,
            ViewDimension: D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                RaytracingAccelerationStructure: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_SRV {
                    Location: tlas.host_gpuva,
                },
            },
        };
        // SAFETY: the shader-visible descriptor slot is unique and the TLAS is retained.
        unsafe {
            host.device
                .CreateShaderResourceView(None::<&ID3D12Resource>, Some(&srv), srv_cpu);
        }

        let output = buffer(
            &host.device,
            16,
            D3D12_HEAP_TYPE_DEFAULT,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        );
        let readback = buffer(
            &host.device,
            16,
            D3D12_HEAP_TYPE_READBACK,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        );
        let list = title_list.host().raytracing_list4().expect("DXR 1.1 list");
        // SAFETY: all root parameters, descriptors and resources are live for this recording.
        unsafe {
            list.SetDescriptorHeaps(&[Some(descriptor_heap.clone())]);
            list.SetComputeRootSignature(&root);
            list.SetPipelineState(&pso);
            list.SetComputeRootDescriptorTable(0, srv_gpu);
            list.SetComputeRootUnorderedAccessView(1, output.GetGPUVirtualAddress());
            list.Dispatch(1, 1, 1);
            let barrier = crate::host::transition(
                &output,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            );
            list.ResourceBarrier(&[barrier]);
            list.CopyBufferRegion(&readback, 0, &output, 0, 16);
        }
        title_list.host().close();
        host.execute(&[title_list.host()]);

        let mut mapped = std::ptr::null_mut();
        // SAFETY: submission completed; readback memory is CPU-readable.
        unsafe {
            readback
                .Map(0, None, Some(&mut mapped))
                .expect("map RayQuery readback");
        }
        let values = unsafe { std::ptr::read_unaligned(mapped.cast::<[u32; 4]>()) };
        unsafe { readback.Unmap(0, None) };
        assert_eq!(values[0], 1, "expected COMMITTED_TRIANGLE_HIT");
        let ray_t = f32::from_bits(values[1]);
        let bary_x = f32::from_bits(values[2]);
        let bary_y = f32::from_bits(values[3]);
        assert!((ray_t - 1.0).abs() < 0.01, "ray t was {ray_t}");
        assert!((bary_x - 0.25).abs() < 0.02, "barycentric x was {bary_x}");
        assert!((bary_y - 0.5).abs() < 0.02, "barycentric y was {bary_y}");
    }
}


#[cfg(all(test, windows))]
mod ray_query_hardware_smoke {
    use super::{ConsoleTriangleGeometry, NATIVE_AS, try_build_tlas, try_build_triangle_blas};
    use std::sync::atomic::{AtomicU64, Ordering};
    use windows::core::Interface;
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R32_TYPELESS, DXGI_SAMPLE_DESC};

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
            .get(tlas_console)
            .expect("completed TLAS should be in the native AS registry");

        let shader = victory_shader::emit::ray_query_smoke_shader();
        assert_eq!(shader.root_rtases, [0]);
        assert_eq!(shader.root_uavs, [0]);
        let shader_host = victory_shader::emit::host::Host {
            device: host.device.clone(),
        };
        let (root, pso) = shader_host
            .compute_pipeline(&shader)
            .unwrap_or_else(|e| panic!("RayQuery cs_6_5 pipeline creation failed: {e}"));

        // Root parameters are sorted by (register, kind): u0 is parameter
        // zero and t0 (RTAS) is parameter one.
        let heap = unsafe {
            host.device
                .CreateDescriptorHeap::<ID3D12DescriptorHeap>(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 2,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    ..Default::default()
                })
                .expect("shader-visible descriptor heap")
        };
        let increment = unsafe {
            host.device.GetDescriptorHandleIncrementSize(
                D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            )
        };
        let cpu_start = unsafe { heap.GetCPUDescriptorHandleForHeapStart() };
        let gpu_start = unsafe { heap.GetGPUDescriptorHandleForHeapStart() };
        let rtas_cpu = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cpu_start.ptr };
        let uav_cpu = D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: cpu_start.ptr + increment as usize,
        };
        unsafe {
            host.device.CopyDescriptorsSimple(
                1,
                rtas_cpu,
                native_tlas.srv_cpu,
                D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            );
        }

        let output = unsafe {
            let mut made = None;
            host.device
                .CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES {
                        Type: D3D12_HEAP_TYPE_DEFAULT,
                        ..Default::default()
                    },
                    D3D12_HEAP_FLAG_NONE,
                    &buffer_desc(16, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS),
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    None,
                    &mut made,
                )
                .expect("RayQuery output UAV");
            made.expect("output resource")
        };
        let uav_desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_UAV {
                    FirstElement: 0,
                    NumElements: 4,
                    StructureByteStride: 0,
                    CounterOffsetInBytes: 0,
                    Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                },
            },
        };
        unsafe {
            host.device
                .CreateUnorderedAccessView(&output, None, Some(&uav_desc), uav_cpu);
        }
        let readback = unsafe {
            let mut made = None;
            host.device
                .CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES {
                        Type: D3D12_HEAP_TYPE_READBACK,
                        ..Default::default()
                    },
                    D3D12_HEAP_FLAG_NONE,
                    &buffer_desc(16, D3D12_RESOURCE_FLAG_NONE),
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut made,
                )
                .expect("RayQuery readback buffer");
            made.expect("readback resource")
        };

        unsafe {
            let queue = host.device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                ..Default::default()
            }).expect("RayQuery command queue");
            let allocator = host.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                .expect("RayQuery command allocator");
            let list: ID3D12GraphicsCommandList = host.device.CreateCommandList(
                0,
                D3D12_COMMAND_LIST_TYPE_DIRECT,
                &allocator,
                &pso,
            ).expect("RayQuery command list");
            list.SetDescriptorHeaps(&[Some(heap.clone())]);
            list.SetComputeRootSignature(&root);
            list.SetComputeRootDescriptorTable(
                0,
                D3D12_GPU_DESCRIPTOR_HANDLE {
                    ptr: gpu_start.ptr + u64::from(increment),
                },
            );
            list.SetComputeRootDescriptorTable(1, gpu_start);
            list.Dispatch(1, 1, 1);
            let barrier = transition(
                &output,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            );
            list.ResourceBarrier(&[barrier]);
            list.CopyBufferRegion(&readback, 0, &output, 0, 16);
            list.Close().expect("close RayQuery list");
            queue.ExecuteCommandLists(&[Some(list.cast().expect("command-list interface"))]);
            let fence = host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE)
                .expect("RayQuery fence");
            queue.Signal(&fence, 1).expect("signal RayQuery fence");
            while fence.GetCompletedValue() < 1 {
                if let Err(error) = host.device.GetDeviceRemovedReason() {
                    panic!("device removed during RayQuery smoke test: {error}");
                }
                std::thread::yield_now();
            }
            let mut mapped = std::ptr::null_mut();
            readback.Map(0, None, Some(&mut mapped)).expect("map RayQuery readback");
            let values = std::slice::from_raw_parts(mapped.cast::<u32>(), 4).to_vec();
            readback.Unmap(0, None);

            assert_eq!(values[0], 1, "expected committed triangle hit; result={values:x?}");
            let t = f32::from_bits(values[1]);
            let u = f32::from_bits(values[2]);
            let v = f32::from_bits(values[3]);
            assert!((t - 5.0).abs() < 0.01, "expected t=5, got {t}; result={values:x?}");
            assert!((u - 0.25).abs() < 0.01, "expected barycentric u=0.25, got {u}; result={values:x?}");
            assert!((v - 0.5).abs() < 0.01, "expected barycentric v=0.5, got {v}; result={values:x?}");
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
