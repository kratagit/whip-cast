//! Paints egui's output (the menu and player controls) with D3D11, over the video, in the same
//! swap chain. egui hands over textured triangle meshes in logical points; this uploads them
//! into one dynamic vertex and index buffer per frame and draws each mesh with its clip rect.

use std::collections::HashMap;

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::{Result, s};

use crate::hw::{blob_bytes, compile};

const SHADER: &str = r#"
cbuffer Screen : register(b0) { float2 screen; float2 pad; };
struct VsIn { float2 pos : POSITION; float2 uv : TEXCOORD0; float4 color : COLOR0; };
struct VsOut { float4 pos : SV_Position; float2 uv : TEXCOORD0; float4 color : COLOR0; };

VsOut vs(VsIn i) {
    VsOut o;
    o.pos = float4(i.pos.x / screen.x * 2.0 - 1.0, 1.0 - i.pos.y / screen.y * 2.0, 0.0, 1.0);
    o.uv = i.uv;
    o.color = i.color;
    return o;
}

Texture2D tex : register(t0);
SamplerState samp : register(s0);

// egui works in gamma space with premultiplied alpha, and so does this swap chain.
float4 ps(VsOut i) : SV_Target { return i.color * tex.Sample(samp, i.uv); }
"#;

#[repr(C)]
#[derive(Clone, Copy)]
struct Vertex {
    pos: [f32; 2],
    uv: [f32; 2],
    color: [u8; 4],
}

struct Texture {
    texture: ID3D11Texture2D,
    view: ID3D11ShaderResourceView,
}

pub struct UiPainter {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    layout: ID3D11InputLayout,
    screen: ID3D11Buffer,
    blend: ID3D11BlendState,
    raster: ID3D11RasterizerState,
    sampler: ID3D11SamplerState,
    vertices: Option<(ID3D11Buffer, usize)>,
    indices: Option<(ID3D11Buffer, usize)>,
    textures: HashMap<egui::TextureId, Texture>,
}

impl UiPainter {
    pub fn new(device: &ID3D11Device) -> Result<Self> {
        unsafe {
            let vs_code = compile(SHADER, s!("vs"), s!("vs_5_0"))?;
            let ps_code = compile(SHADER, s!("ps"), s!("ps_5_0"))?;
            let mut vs = None;
            device.CreateVertexShader(blob_bytes(&vs_code), None, Some(&mut vs))?;
            let mut ps = None;
            device.CreatePixelShader(blob_bytes(&ps_code), None, Some(&mut ps))?;

            let element = |name, format, offset| D3D11_INPUT_ELEMENT_DESC {
                SemanticName: name,
                SemanticIndex: 0,
                Format: format,
                InputSlot: 0,
                AlignedByteOffset: offset,
                InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                InstanceDataStepRate: 0,
            };
            let elements = [
                element(s!("POSITION"), DXGI_FORMAT_R32G32_FLOAT, 0),
                element(s!("TEXCOORD"), DXGI_FORMAT_R32G32_FLOAT, 8),
                element(s!("COLOR"), DXGI_FORMAT_R8G8B8A8_UNORM, 16),
            ];
            let mut layout = None;
            device.CreateInputLayout(&elements, blob_bytes(&vs_code), Some(&mut layout))?;

            let mut screen = None;
            device.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: 16,
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut screen),
            )?;

            let mut blend_desc = D3D11_BLEND_DESC::default();
            blend_desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: D3D11_BLEND_ONE,
                DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_ONE,
                DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            };
            let mut blend = None;
            device.CreateBlendState(&blend_desc, Some(&mut blend))?;

            let mut raster = None;
            device.CreateRasterizerState(
                &D3D11_RASTERIZER_DESC {
                    FillMode: D3D11_FILL_SOLID,
                    CullMode: D3D11_CULL_NONE,
                    ScissorEnable: true.into(),
                    DepthClipEnable: true.into(),
                    ..Default::default()
                },
                Some(&mut raster),
            )?;

            let mut sampler = None;
            device.CreateSamplerState(
                &D3D11_SAMPLER_DESC {
                    Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                    AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                    MaxLOD: f32::MAX,
                    ..Default::default()
                },
                Some(&mut sampler),
            )?;

            Ok(Self {
                vs: vs.unwrap(),
                ps: ps.unwrap(),
                layout: layout.unwrap(),
                screen: screen.unwrap(),
                blend: blend.unwrap(),
                raster: raster.unwrap(),
                sampler: sampler.unwrap(),
                vertices: None,
                indices: None,
                textures: HashMap::new(),
            })
        }
    }

    /// Creates or patches textures (the font atlas, mostly). Call before `paint`.
    pub fn set_textures(&mut self, device: &ID3D11Device, ctx: &ID3D11DeviceContext, delta: &egui::TexturesDelta) {
        for (id, deltas) in &delta.set {
            for d in deltas {
                let egui::ImageData::Color(image) = &d.image;
                let (w, h) = (d.image.width(), d.image.height());
                let bytes = image.as_raw();
                let result = match (d.pos, self.textures.get(id)) {
                    (Some([x, y]), Some(tex)) => unsafe {
                        let area = D3D11_BOX {
                            left: x as u32,
                            top: y as u32,
                            front: 0,
                            right: (x + w) as u32,
                            bottom: (y + h) as u32,
                            back: 1,
                        };
                        ctx.UpdateSubresource(&tex.texture, 0, Some(&area), bytes.as_ptr().cast(), (w * 4) as u32, 0);
                        Ok(())
                    },
                    _ => create_texture(device, w, h, bytes).map(|t| {
                        self.textures.insert(*id, t);
                    }),
                };
                if let Err(e) = result {
                    eprintln!("[ui] texture {id:?}: {e}");
                }
            }
        }
    }

    /// Releases textures egui no longer needs. Call after `paint`.
    pub fn free_textures(&mut self, delta: &egui::TexturesDelta) {
        for id in &delta.free {
            self.textures.remove(id);
        }
    }

    /// Draws into the currently bound render target of `width`×`height` pixels.
    pub fn paint(
        &mut self,
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        primitives: &[egui::ClippedPrimitive],
        pixels_per_point: f32,
        width: u32,
        height: u32,
    ) -> Result<()> {
        let meshes: Vec<_> = primitives
            .iter()
            .filter_map(|p| match &p.primitive {
                egui::epaint::Primitive::Mesh(m) if !m.indices.is_empty() => Some((p.clip_rect, m)),
                _ => None,
            })
            .collect();
        if meshes.is_empty() {
            return Ok(());
        }
        let vertex_count: usize = meshes.iter().map(|(_, m)| m.vertices.len()).sum();
        let index_count: usize = meshes.iter().map(|(_, m)| m.indices.len()).sum();
        let vb = ensure_buffer(device, &mut self.vertices, vertex_count * size_of::<Vertex>(), D3D11_BIND_VERTEX_BUFFER)?;
        let ib = ensure_buffer(device, &mut self.indices, index_count * 4, D3D11_BIND_INDEX_BUFFER)?;

        unsafe {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&vb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))?;
            let mut out = mapped.pData.cast::<Vertex>();
            for (_, m) in &meshes {
                for v in &m.vertices {
                    out.write(Vertex { pos: [v.pos.x, v.pos.y], uv: [v.uv.x, v.uv.y], color: v.color.to_array() });
                    out = out.add(1);
                }
            }
            ctx.Unmap(&vb, 0);
            ctx.Map(&ib, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))?;
            let mut out = mapped.pData.cast::<u32>();
            for (_, m) in &meshes {
                std::ptr::copy_nonoverlapping(m.indices.as_ptr(), out, m.indices.len());
                out = out.add(m.indices.len());
            }
            ctx.Unmap(&ib, 0);

            let screen = [width as f32 / pixels_per_point, height as f32 / pixels_per_point, 0.0, 0.0];
            ctx.UpdateSubresource(&self.screen, 0, None, screen.as_ptr().cast(), 0, 0);

            let stride = size_of::<Vertex>() as u32;
            let offset = 0u32;
            ctx.IASetVertexBuffers(0, 1, Some(&Some(vb.clone())), Some(&stride), Some(&offset));
            ctx.IASetIndexBuffer(&ib, DXGI_FORMAT_R32_UINT, 0);
            ctx.IASetInputLayout(&self.layout);
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.VSSetShader(&self.vs, None);
            ctx.VSSetConstantBuffers(0, Some(&[Some(self.screen.clone())]));
            ctx.PSSetShader(&self.ps, None);
            ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            ctx.OMSetBlendState(&self.blend, None, 0xffff_ffff);
            ctx.RSSetState(&self.raster);

            let (mut first_index, mut base_vertex) = (0u32, 0i32);
            for (clip, m) in &meshes {
                let rect = RECT {
                    left: (clip.min.x * pixels_per_point).round().clamp(0.0, width as f32) as i32,
                    top: (clip.min.y * pixels_per_point).round().clamp(0.0, height as f32) as i32,
                    right: (clip.max.x * pixels_per_point).round().clamp(0.0, width as f32) as i32,
                    bottom: (clip.max.y * pixels_per_point).round().clamp(0.0, height as f32) as i32,
                };
                if rect.right > rect.left && rect.bottom > rect.top {
                    if let Some(tex) = self.textures.get(&m.texture_id) {
                        ctx.RSSetScissorRects(Some(&[rect]));
                        ctx.PSSetShaderResources(0, Some(&[Some(tex.view.clone())]));
                        ctx.DrawIndexed(m.indices.len() as u32, first_index, base_vertex);
                    }
                }
                first_index += m.indices.len() as u32;
                base_vertex += m.vertices.len() as i32;
            }

            // Leave the pipeline as the video pass expects it: no blending, no scissor.
            ctx.OMSetBlendState(None, None, 0xffff_ffff);
            ctx.RSSetState(None);
            ctx.IASetInputLayout(None);
            ctx.IASetVertexBuffers(0, 1, Some(&None), Some(&0), Some(&0));
        }
        Ok(())
    }
}

fn create_texture(device: &ID3D11Device, width: usize, height: usize, rgba: &[u8]) -> Result<Texture> {
    unsafe {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width as u32,
            Height: height as u32,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let data = D3D11_SUBRESOURCE_DATA {
            pSysMem: rgba.as_ptr().cast(),
            SysMemPitch: (width * 4) as u32,
            SysMemSlicePitch: 0,
        };
        let mut texture = None;
        device.CreateTexture2D(&desc, Some(&data), Some(&mut texture))?;
        let texture = texture.unwrap();
        let mut view = None;
        device.CreateShaderResourceView(&texture, None, Some(&mut view))?;
        Ok(Texture { texture, view: view.unwrap() })
    }
}

/// Returns a dynamic buffer of at least `bytes`, growing (doubling) the cached one when needed.
fn ensure_buffer(
    device: &ID3D11Device,
    slot: &mut Option<(ID3D11Buffer, usize)>,
    bytes: usize,
    bind: D3D11_BIND_FLAG,
) -> Result<ID3D11Buffer> {
    if let Some((buffer, capacity)) = slot.as_ref() {
        if *capacity >= bytes {
            return Ok(buffer.clone());
        }
    }
    let capacity = bytes.next_power_of_two().max(64 * 1024);
    let mut buffer = None;
    unsafe {
        device.CreateBuffer(
            &D3D11_BUFFER_DESC {
                ByteWidth: capacity as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: bind.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                ..Default::default()
            },
            None,
            Some(&mut buffer),
        )?;
    }
    let buffer = buffer.unwrap();
    *slot = Some((buffer.clone(), capacity));
    Ok(buffer)
}
