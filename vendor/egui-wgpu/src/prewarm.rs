//! rustudio: large textures made and cleared ahead of need on another
//! thread. Making a texture is cheap; on integrated GPUs the first use of a
//! large one (the driver allocating and zeroing its memory) costs the
//! submitting thread tens of milliseconds. A texture taken from here holds
//! transparent black (all zero) in every mip level, as a new texture does.
//!
//! It also keeps whether the device may be used from more than one thread
//! at all ([`one_gpu_thread`]): not on OpenGL.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

/// Set once a device on the OpenGL backend is made (see [`one_gpu_thread`]).
static ONE_GPU_THREAD: AtomicBool = AtomicBool::new(false);

/// Notes the backend of a device just made; `RenderState::create` calls it,
/// as does anything else that makes a device rustudio draws with.
pub fn note_backend(backend: wgpu::Backend) {
    if backend == wgpu::Backend::Gl {
        ONE_GPU_THREAD.store(true, Ordering::Release);
    }
}

/// True when the GPU must only be used from the thread that draws: the
/// OpenGL backend. A GL device is one context that wgpu-hal hands from
/// thread to thread behind a lock (`gles::AdapterContext`), so work on a
/// second thread runs no sooner, only takes turns with the frame; and on
/// Windows that lock panics after waiting one second (wgl.rs
/// `CONTEXT_LOCK_TIMEOUT_SECS`, "Could not lock adapter context. This is
/// most-likely a deadlock."), which an Intel HD 4000 compiling a pipeline
/// or uploading a light grid on another thread outlasts. Code that would
/// make, write, submit or drop GPU objects on a worker does it on the
/// calling thread instead when this is set (rustudio-render's
/// `render_thread` describes the threads involved).
pub fn one_gpu_thread() -> bool {
    ONE_GPU_THREAD.load(Ordering::Acquire)
}

/// What a pooled texture is (2D, one layer, one sample).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Key {
    pub width: u32,
    pub height: u32,
    pub mip_levels: u32,
    pub format: wgpu::TextureFormat,
    /// The usages asked for (RENDER_ATTACHMENT is added for the clear).
    pub usage: wgpu::TextureUsages,
}

struct Pool {
    ready: Vec<(Key, wgpu::Texture)>,
    making: Vec<Key>,
    /// Keys already handed out: not made again (`prewarm_once`).
    served: Vec<Key>,
}

static POOL: Mutex<Pool> = Mutex::new(Pool { ready: Vec::new(), making: Vec::new(), served: Vec::new() });

fn pool() -> std::sync::MutexGuard<'static, Pool> {
    POOL.lock().unwrap_or_else(|e| e.into_inner())
}

/// Starts making a texture for `key` on a thread (once: nothing happens
/// while one is being made or waits).
pub fn prewarm(device: &wgpu::Device, queue: &wgpu::Queue, key: Key) {
    prewarm_inner(device, queue, key, false);
}

/// `prewarm`, unless a texture for `key` was already taken once.
pub fn prewarm_once(device: &wgpu::Device, queue: &wgpu::Queue, key: Key) {
    prewarm_inner(device, queue, key, true);
}

fn prewarm_inner(device: &wgpu::Device, queue: &wgpu::Queue, key: Key, once: bool) {
    // (on one GPU thread a prewarm thread only waits for the frame's hold
    // of the context and then makes the texture as the frame would)
    if one_gpu_thread() {
        return;
    }
    {
        let mut p = pool();
        if p.making.contains(&key) || p.ready.iter().any(|(k, _)| *k == key) || (once && p.served.contains(&key)) {
            return;
        }
        p.making.push(key);
    }
    let (device, queue) = (device.clone(), queue.clone());
    let spawned = std::thread::Builder::new().name("gpu-prewarm".into()).spawn(move || {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("prewarmed"),
            size: wgpu::Extent3d { width: key.width, height: key.height, depth_or_array_layers: 1 },
            mip_level_count: key.mip_levels,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: key.format,
            usage: key.usage | wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("prewarm clear") });
        for level in 0..key.mip_levels {
            let view = texture.create_view(&wgpu::TextureViewDescriptor {
                base_mip_level: level,
                mip_level_count: Some(1),
                ..Default::default()
            });
            enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("prewarm clear"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
        }
        queue.submit([enc.finish()]);
        let mut p = pool();
        p.making.retain(|k| *k != key);
        p.ready.push((key, texture));
    });
    if spawned.is_err() {
        pool().making.retain(|k| *k != key);
    }
}

/// A made texture for `key`, if one is ready.
pub fn take(key: Key) -> Option<wgpu::Texture> {
    let mut p = pool();
    let i = p.ready.iter().position(|(k, _)| *k == key)?;
    if !p.served.contains(&key) {
        p.served.push(key);
    }
    if std::env::var_os("RUSTUDIO_ATLAS_TRACE").is_some() {
        eprintln!("[prewarm] took {}x{} ({} levels)", key.width, key.height, key.mip_levels);
    }
    Some(p.ready.swap_remove(i).1)
}

/// Drops ready textures no one took that are not for `keep`.
pub fn drop_except(keep: &[Key]) {
    let mut gone = Vec::new();
    pool().ready.retain_mut(|(k, t)| {
        let keep = keep.contains(k);
        if !keep {
            gone.push(t.clone());
        }
        keep
    });
    #[cfg(target_arch = "wasm32")]
    {
        for t in gone {
            t.destroy();
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    drop_later(gone);
}

/// Drops `value` (textures, views, bind groups no longer used) on a thread:
/// freeing a large texture's memory can cost an integrated GPU's driver
/// tens of milliseconds. On one GPU thread ([`one_gpu_thread`]) `value` is
/// dropped here: freeing a GPU object there takes the context, and the drop
/// thread waiting on a frame that holds it for over a second panics.
/// Values with no GPU objects in them go to [`drop_data_later`].
pub fn drop_later<T: Send + 'static>(value: T) {
    if one_gpu_thread() {
        drop(value);
        return;
    }
    drop_data_later(value);
}

/// Drops `value` on the drop thread on every backend: only for values that
/// hold no GPU objects (a multi-MB voxel grid, a scene's inputs).
pub fn drop_data_later<T: Send + 'static>(value: T) {
    type Job = Box<dyn Send>;
    static DROPPER: Mutex<Option<std::sync::mpsc::Sender<Job>>> = Mutex::new(None);
    let mut d = DROPPER.lock().unwrap_or_else(|e| e.into_inner());
    if d.is_none() {
        let (tx, rx) = std::sync::mpsc::channel::<Job>();
        if std::thread::Builder::new().name("gpu-drop".into()).spawn(move || for job in rx { drop(job) }).is_ok() {
            *d = Some(tx);
        }
    }
    match d.as_ref() {
        Some(tx) => {
            if let Err(e) = tx.send(Box::new(value)) {
                drop(e);
            }
        }
        None => drop(value),
    }
}

/// Destroys `textures` (and drops `rest`) on the drop thread: `destroy`
/// frees the memory there, instead of when wgpu next collects resources on
/// the thread that submits. Only for textures nothing will draw with again.
pub fn destroy_later<T: Send + 'static>(textures: Vec<wgpu::Texture>, rest: T) {
    struct Destroy(Vec<wgpu::Texture>);
    impl Drop for Destroy {
        fn drop(&mut self) {
            for t in &self.0 {
                t.destroy();
            }
        }
    }
    drop_later((Destroy(textures), rest));
}

/// What the window painter runs before it touches the queue: rustudio's
/// render thread join (the viewport texture egui shows was drawn there).
static BEFORE_PAINT: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

pub fn set_before_paint(f: fn()) {
    let _ = BEFORE_PAINT.set(f);
}

#[cfg_attr(not(feature = "winit"), allow(dead_code))]
pub(crate) fn before_paint() {
    if let Some(f) = BEFORE_PAINT.get() {
        f();
    }
}
