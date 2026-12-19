//! Windows hardware path: Media Foundation's H.264 decoder on DXVA, presented with D3D11.
//!
//! The decoder writes NV12 into GPU textures from its own pool; each finished picture is copied
//! GPU-side into one texture we own, and the renderer samples that texture directly. No pixel
//! ever crosses to the CPU, which is what keeps CPU use near what a browser needs.
//!
//! One D3D11 device is shared by the decoder thread and the UI thread. It is created with
//! multithread protection, which Media Foundation requires and which makes each immediate-context
//! call atomic. The copy and the draw only share the frame texture, guarded by a mutex.

use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::ptr::null_mut;
use std::sync::Mutex;

use windows::Win32::Foundation::{HMODULE, HWND};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_SRV_DIMENSION_TEXTURE2D,
    ID3DBlob,
};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER};
use windows::core::{Interface, PCSTR, Result, s};

/// The NV12 picture the renderer draws, with one shader view per plane.
struct FrameTexture {
    texture: ID3D11Texture2D,
    luma: ID3D11ShaderResourceView,
    chroma: ID3D11ShaderResourceView,
    width: u32,
    height: u32,
}

/// The shared D3D11 device plus the latest decoded picture.
pub struct Gpu {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    frame: Mutex<Option<FrameTexture>>,
}

// D3D11 devices are free-threaded, and the immediate context is multithread-protected below.
unsafe impl Send for Gpu {}
unsafe impl Sync for Gpu {}

impl Gpu {
    pub fn new() -> Result<Self> {
        unsafe {
            MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)?;
            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
            let device: ID3D11Device = device.unwrap();
            let context: ID3D11DeviceContext = context.unwrap();
            let _ = device.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);
            // At most one queued frame between Present and the screen: lowest display latency.
            device.cast::<IDXGIDevice1>()?.SetMaximumFrameLatency(1)?;
            Ok(Self { device, context, frame: Mutex::new(None) })
        }
    }

    pub fn adapter_name(&self) -> String {
        unsafe {
            self.device
                .cast::<IDXGIDevice>()
                .and_then(|d| d.GetAdapter())
                .and_then(|a| a.GetDesc())
                .map(|d| String::from_utf16_lossy(&d.Description).trim_end_matches('\0').to_owned())
                .unwrap_or_default()
        }
    }

    /// Copies a decoded picture (one array slice of the decoder's texture) into our texture.
    fn store(&self, src: &ID3D11Texture2D, subresource: u32, width: u32, height: u32) -> Result<()> {
        let mut frame = self.frame.lock().unwrap();
        if !frame.as_ref().is_some_and(|f| f.width == width && f.height == height) {
            *frame = Some(self.create_frame(width, height)?);
            eprintln!("[hw] video {width}x{height}");
        }
        let dst = frame.as_ref().unwrap();
        // The decoder's surfaces are padded (1080 → 1088); copy only the visible area.
        let area = D3D11_BOX { left: 0, top: 0, front: 0, right: width, bottom: height, back: 1 };
        unsafe {
            self.context.CopySubresourceRegion(&dst.texture, 0, 0, 0, 0, src, subresource, Some(&area));
        }
        Ok(())
    }

    fn create_frame(&self, width: u32, height: u32) -> Result<FrameTexture> {
        unsafe {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut texture = None;
            self.device.CreateTexture2D(&desc, None, Some(&mut texture))?;
            let texture = texture.unwrap();
            // NV12 is read as two views: R8 for the full-size Y plane, R8G8 for interleaved UV.
            let view = |format| -> Result<ID3D11ShaderResourceView> {
                let desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                    Format: format,
                    ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1 },
                    },
                };
                let mut srv = None;
                self.device.CreateShaderResourceView(&texture, Some(&desc), Some(&mut srv))?;
                Ok(srv.unwrap())
            };
            Ok(FrameTexture {
                luma: view(DXGI_FORMAT_R8_UNORM)?,
                chroma: view(DXGI_FORMAT_R8G8_UNORM)?,
                texture,
                width,
                height,
            })
        }
    }
}

/// Media Foundation H.264 decoder bound to the shared device (DXVA hardware decoding).
pub struct Decoder {
    transform: IMFTransform,
    width: u32,
    height: u32,
    time: i64,
}

impl Decoder {
    /// Must be called on the thread that will decode; initializes COM there.
    pub fn new(gpu: &Gpu) -> Result<Self> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let transform: IMFTransform =
                CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)?;

            let attributes = transform.GetAttributes()?;
            if attributes.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) == 0 {
                return Err(windows::core::Error::new(
                    windows::core::HRESULT(0x80004001u32 as i32),
                    "H.264 decoder is not D3D11 aware",
                ));
            }
            // Emit each picture as soon as it is decoded instead of buffering for reordering.
            attributes.SetUINT32(&CODECAPI_AVLowLatencyMode, 1)?;

            let mut token = 0u32;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.unwrap();
            manager.ResetDevice(&gpu.device, token)?;
            transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;

            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            input.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            transform.SetInputType(0, &input, 0)?;

            let mut decoder = Self { transform, width: 0, height: 0, time: 0 };
            decoder.choose_output_type()?;
            decoder.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            decoder.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(decoder)
        }
    }

    /// Picks NV12 output; called at start and whenever the stream format changes (SPS).
    fn choose_output_type(&mut self) -> Result<()> {
        unsafe {
            for i in 0.. {
                let ty = self.transform.GetOutputAvailableType(0, i)?;
                if ty.GetGUID(&MF_MT_SUBTYPE)? != MFVideoFormat_NV12 {
                    continue;
                }
                self.transform.SetOutputType(0, &ty, 0)?;
                let size = ty.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
                (self.width, self.height) = ((size >> 32) as u32, size as u32);
                // The visible picture is the display aperture, not the padded coded size.
                let mut area = MFVideoArea::default();
                let mut len = 0u32;
                if ty
                    .GetBlob(
                        &MF_MT_MINIMUM_DISPLAY_APERTURE,
                        std::slice::from_raw_parts_mut(
                            (&raw mut area).cast::<u8>(),
                            size_of::<MFVideoArea>(),
                        ),
                        Some(&mut len),
                    )
                    .is_ok()
                    && area.Area.cx > 0
                {
                    (self.width, self.height) = (area.Area.cx as u32, area.Area.cy as u32);
                }
                return Ok(());
            }
            unreachable!()
        }
    }

    /// Feeds one Annex B access unit; every picture that comes out is stored into `gpu`.
    /// Returns how many pictures were produced.
    /// With `show` false (paused) pictures are decoded, to keep references intact, but not shown.
    pub fn decode(&mut self, unit: &[u8], gpu: &Gpu, show: bool) -> Result<u32> {
        unsafe {
            let buffer = MFCreateMemoryBuffer(unit.len() as u32)?;
            let mut ptr = null_mut();
            buffer.Lock(&mut ptr, None, None)?;
            std::ptr::copy_nonoverlapping(unit.as_ptr(), ptr, unit.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(unit.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            // Timestamps only need to be monotonic for the decoder; display is "as soon as ready".
            sample.SetSampleTime(self.time)?;
            sample.SetSampleDuration(166_666)?;
            self.time += 166_666;

            let mut produced = self.drain(gpu, show)?;
            match self.transform.ProcessInput(0, &sample, 0) {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_NOTACCEPTING => {
                    produced += self.drain(gpu, show)?;
                    self.transform.ProcessInput(0, &sample, 0)?;
                }
                Err(e) => return Err(e),
            }
            Ok(produced + self.drain(gpu, show)?)
        }
    }

    fn drain(&mut self, gpu: &Gpu, show: bool) -> Result<u32> {
        let mut produced = 0;
        loop {
            let mut out = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(None),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let result = unsafe { self.transform.ProcessOutput(0, &mut out, &mut status) };
            let sample = unsafe { ManuallyDrop::take(&mut out[0].pSample) };
            drop(unsafe { ManuallyDrop::take(&mut out[0].pEvents) });
            match result {
                Ok(()) => {
                    if let Some(sample) = sample {
                        if show {
                            self.present(&sample, gpu)?;
                            produced += 1;
                        }
                    }
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(produced),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => self.choose_output_type()?,
                Err(e) => return Err(e),
            }
        }
    }

    fn present(&self, sample: &IMFSample, gpu: &Gpu) -> Result<()> {
        unsafe {
            let dxgi: IMFDXGIBuffer = sample.GetBufferByIndex(0)?.cast()?;
            let mut raw: *mut c_void = null_mut();
            dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw)?;
            let texture = ID3D11Texture2D::from_raw(raw);
            gpu.store(&texture, dxgi.GetSubresourceIndex()?, self.width, self.height)
        }
    }
}

const SHADER: &str = r#"
cbuffer Params : register(b0) { float2 scale; float2 pad; };
struct VsOut { float4 pos : SV_Position; float2 uv : TEXCOORD0; };

VsOut vs(uint i : SV_VertexID) {
    const float2 corners[6] = {
        float2(-1, -1), float2(-1, 1), float2(1, -1),
        float2(1, -1), float2(-1, 1), float2(1, 1) };
    float2 c = corners[i];
    VsOut o;
    o.pos = float4(c * scale, 0, 1);
    o.uv = float2(c.x * 0.5 + 0.5, 0.5 - c.y * 0.5);
    return o;
}

Texture2D<float> luma : register(t0);
Texture2D<float2> chroma : register(t1);
SamplerState samp : register(s0);

float4 ps(VsOut i) : SV_Target {
    // BT.709 limited range, as WebRTC H.264 encoders emit for HD.
    float y = (luma.Sample(samp, i.uv) - 16.0 / 255.0) * (255.0 / 219.0);
    float2 uv = (chroma.Sample(samp, i.uv) - 128.0 / 255.0) * (255.0 / 224.0);
    float3 rgb = float3(
        y + 1.5748 * uv.y,
        y - 0.1873 * uv.x - 0.4681 * uv.y,
        y + 1.8556 * uv.x);
    return float4(saturate(rgb), 1);
}
"#;

/// Presents the shared NV12 frame into a flip-model swap chain on the window.
pub struct Renderer {
    gpu: std::sync::Arc<Gpu>,
    swap_chain: IDXGISwapChain1,
    target: Option<ID3D11RenderTargetView>,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    params: ID3D11Buffer,
    ui: crate::hw_ui::UiPainter,
    blur: crate::hw_blur::Blur,
    back: Option<ID3D11Texture2D>,
    width: u32,
    height: u32,
}

impl Renderer {
    pub fn new(gpu: std::sync::Arc<Gpu>, hwnd: HWND, width: u32, height: u32) -> Result<Self> {
        unsafe {
            let device = &gpu.device;
            let factory: IDXGIFactory2 = device.cast::<IDXGIDevice>()?.GetAdapter()?.GetParent()?;
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: width.max(1),
                Height: height.max(1),
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                ..Default::default()
            };
            let swap_chain = factory.CreateSwapChainForHwnd(device, hwnd, &desc, None, None)?;
            // Fullscreen is handled by the window (F11), not by DXGI's exclusive mode.
            factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER)?;

            let vs_code = compile(SHADER, s!("vs"), s!("vs_5_0"))?;
            let ps_code = compile(SHADER, s!("ps"), s!("ps_5_0"))?;
            let mut vs = None;
            device.CreateVertexShader(blob_bytes(&vs_code), None, Some(&mut vs))?;
            let mut ps = None;
            device.CreatePixelShader(blob_bytes(&ps_code), None, Some(&mut ps))?;

            let sampler_desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MaxLOD: f32::MAX,
                ..Default::default()
            };
            let mut sampler = None;
            device.CreateSamplerState(&sampler_desc, Some(&mut sampler))?;

            let buffer_desc = D3D11_BUFFER_DESC {
                ByteWidth: 16,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                ..Default::default()
            };
            let mut params = None;
            device.CreateBuffer(&buffer_desc, None, Some(&mut params))?;

            let mut renderer = Self {
                gpu: gpu.clone(),
                swap_chain,
                target: None,
                vs: vs.unwrap(),
                ps: ps.unwrap(),
                sampler: sampler.unwrap(),
                params: params.unwrap(),
                ui: crate::hw_ui::UiPainter::new(device)?,
                blur: crate::hw_blur::Blur::new(device)?,
                back: None,
                width: width.max(1),
                height: height.max(1),
            };
            renderer.create_target()?;
            Ok(renderer)
        }
    }

    fn create_target(&mut self) -> Result<()> {
        unsafe {
            let back: ID3D11Texture2D = self.swap_chain.GetBuffer(0)?;
            let mut rtv = None;
            self.gpu.device.CreateRenderTargetView(&back, None, Some(&mut rtv))?;
            self.target = rtv;
            self.back = Some(back);
            Ok(())
        }
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 || (width, height) == (self.width, self.height) {
            return;
        }
        self.target = None;
        self.back = None;
        unsafe {
            self.gpu.context.OMSetRenderTargets(None, None);
            if let Err(e) = self.swap_chain.ResizeBuffers(0, width, height, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0)) {
                eprintln!("[hw] resize failed: {e}");
                return;
            }
        }
        (self.width, self.height) = (width, height);
        if let Err(e) = self.create_target() {
            eprintln!("[hw] render target: {e}");
        }
    }

    /// Draws the video, then the egui overlay (if any), and presents.
    pub fn draw(&mut self, overlay: Option<(&[egui::ClippedPrimitive], f32)>, glass: &[crate::hw_blur::GlassRect]) {
        let Some(target) = self.target.clone() else { return };
        let ctx = &self.gpu.context;
        let frame = self.gpu.frame.lock().unwrap();
        unsafe {
            ctx.ClearRenderTargetView(&target, &[0.0, 0.0, 0.0, 1.0]);
            ctx.OMSetRenderTargets(Some(&[Some(target.clone())]), None);
            ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: self.width as f32,
                Height: self.height as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }]));
            if let Some(f) = frame.as_ref() {
                let video = f.width as f32 / f.height as f32;
                let win = self.width as f32 / self.height as f32;
                let scale: [f32; 4] =
                    if win > video { [video / win, 1.0, 0.0, 0.0] } else { [1.0, win / video, 0.0, 0.0] };
                ctx.UpdateSubresource(&self.params, 0, None, scale.as_ptr().cast(), 0, 0);
                ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                ctx.IASetInputLayout(None);
                ctx.VSSetShader(&self.vs, None);
                ctx.VSSetConstantBuffers(0, Some(&[Some(self.params.clone())]));
                ctx.PSSetShader(&self.ps, None);
                ctx.PSSetShaderResources(0, Some(&[Some(f.luma.clone()), Some(f.chroma.clone())]));
                ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
                ctx.Draw(6, 0);
                // Unbind so the decoder thread's copy into the texture is never blocked by us.
                ctx.PSSetShaderResources(0, Some(&[None, None]));
            }
        }
        drop(frame);
        if let Some(back) = self.back.clone() {
            if let Err(e) = self.blur.apply(&self.gpu.device, ctx, &back, &target, self.width, self.height, glass) {
                eprintln!("[blur] {e}");
            }
        }
        if let Some((primitives, ppp)) = overlay {
            if let Err(e) = self.ui.paint(&self.gpu.device, ctx, primitives, ppp, self.width, self.height) {
                eprintln!("[ui] paint: {e}");
            }
        }
        unsafe {
            let _ = self.swap_chain.Present(1, DXGI_PRESENT(0));
        }
    }

    pub fn set_textures(&mut self, delta: &egui::TexturesDelta) {
        self.ui.set_textures(&self.gpu.device, &self.gpu.context, delta);
    }

    pub fn free_textures(&mut self, delta: &egui::TexturesDelta) {
        self.ui.free_textures(delta);
    }
}

pub(crate) fn compile(source: &str, entry: PCSTR, target: PCSTR) -> Result<ID3DBlob> {
    unsafe {
        let mut code = None;
        let mut errors = None;
        let result = D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            s!("whipcast.hlsl"),
            None,
            None,
            entry,
            target,
            0,
            0,
            &mut code,
            Some(&mut errors),
        );
        if let Some(errors) = errors {
            eprintln!("[hw] shader: {}", String::from_utf8_lossy(blob_bytes(&errors)));
        }
        result?;
        Ok(code.unwrap())
    }
}

pub(crate) fn blob_bytes(blob: &ID3DBlob) -> &[u8] {
    unsafe { std::slice::from_raw_parts(blob.GetBufferPointer().cast(), blob.GetBufferSize()) }
}
