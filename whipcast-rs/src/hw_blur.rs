//! Frosted glass behind the menu, the native take on CSS `backdrop-filter: blur(15px)`.
//!
//! After the video is drawn, the back buffer is copied, shrunk 4× and blurred with a separable
//! Gaussian at that size (cheap: a sixteenth of the pixels). The blurred picture is then pasted
//! back only inside the glass rectangles, with anti-aliased rounded corners, before egui draws
//! its translucent panels on top.

use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::{Result, s};

use crate::hw::{blob_bytes, compile};

/// How much smaller the blur buffers are than the window.
const SCALE: u32 = 4;

const SHADER: &str = r#"
cbuffer Params : register(b0) {
    float4 texel_dir;   // xy: source texel size, zw: blur direction
    float4 rect;        // glass rect in pixels: x0 y0 x1 y1
    float4 screen;      // w, h, corner radius px, opacity
};
Texture2D src : register(t0);
SamplerState samp : register(s0);

struct FullOut { float4 pos : SV_Position; float2 uv : TEXCOORD0; };

FullOut vs_full(uint id : SV_VertexID) {
    FullOut o;
    o.uv = float2((id << 1) & 2, id & 2);
    o.pos = float4(o.uv * float2(2, -2) + float2(-1, 1), 0, 1);
    return o;
}

// 4x downsample: four bilinear taps cover a 4x4 block of source texels.
float4 ps_down(FullOut i) : SV_Target {
    float2 t = texel_dir.xy;
    return 0.25 * (src.Sample(samp, i.uv + t * float2(-1, -1)) + src.Sample(samp, i.uv + t * float2(1, -1))
                 + src.Sample(samp, i.uv + t * float2(-1, 1)) + src.Sample(samp, i.uv + t * float2(1, 1)));
}

// 13-tap Gaussian, sigma 3.75 small texels = 15 px at full size, as in the CSS.
static const float W[7] = { 0.1069, 0.1032, 0.0929, 0.0779, 0.0610, 0.0444, 0.0302 };
float4 ps_blur(FullOut i) : SV_Target {
    float4 sum = src.Sample(samp, i.uv) * W[0];
    [unroll] for (int k = 1; k < 7; k++) {
        float2 o = texel_dir.xy * texel_dir.zw * k;
        sum += (src.Sample(samp, i.uv + o) + src.Sample(samp, i.uv - o)) * W[k];
    }
    return sum / (W[0] + 2 * (W[1] + W[2] + W[3] + W[4] + W[5] + W[6]));
}

struct RectOut { float4 pos : SV_Position; float2 px : TEXCOORD0; };

RectOut vs_rect(uint id : SV_VertexID) {
    const float2 c[6] = { float2(0, 0), float2(1, 0), float2(0, 1), float2(0, 1), float2(1, 0), float2(1, 1) };
    float2 px = lerp(rect.xy, rect.zw, c[id]);
    RectOut o;
    o.px = px;
    o.pos = float4(px.x / screen.x * 2 - 1, 1 - px.y / screen.y * 2, 0, 1);
    return o;
}

float4 ps_comp(RectOut i) : SV_Target {
    float3 color = src.Sample(samp, i.px / screen.xy).rgb;
    float2 half_size = (rect.zw - rect.xy) * 0.5;
    float r = min(screen.z, min(half_size.x, half_size.y));
    float2 q = abs(i.px - (rect.xy + half_size)) - (half_size - r);
    float d = length(max(q, 0)) + min(max(q.x, q.y), 0) - r;
    float a = saturate(0.5 - d) * screen.w;
    return float4(color * a, a);
}
"#;

/// A glass region in physical pixels.
#[derive(Clone, Copy, Debug)]
pub struct GlassRect {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
    pub radius: f32,
    pub opacity: f32,
}

struct Target {
    texture: ID3D11Texture2D,
    rtv: Option<ID3D11RenderTargetView>,
    srv: ID3D11ShaderResourceView,
}

pub struct Blur {
    vs_full: ID3D11VertexShader,
    vs_rect: ID3D11VertexShader,
    ps_down: ID3D11PixelShader,
    ps_blur: ID3D11PixelShader,
    ps_comp: ID3D11PixelShader,
    params: ID3D11Buffer,
    sampler: ID3D11SamplerState,
    blend: ID3D11BlendState,
    size: (u32, u32),
    /// Copy of the back buffer, then two ping-pong buffers at 1/SCALE size.
    buffers: Option<[Target; 3]>,
}

impl Blur {
    pub fn new(device: &ID3D11Device) -> Result<Self> {
        unsafe {
            let vs = |entry| -> Result<ID3D11VertexShader> {
                let code = compile(SHADER, entry, s!("vs_5_0"))?;
                let mut out = None;
                device.CreateVertexShader(blob_bytes(&code), None, Some(&mut out))?;
                Ok(out.unwrap())
            };
            let ps = |entry| -> Result<ID3D11PixelShader> {
                let code = compile(SHADER, entry, s!("ps_5_0"))?;
                let mut out = None;
                device.CreatePixelShader(blob_bytes(&code), None, Some(&mut out))?;
                Ok(out.unwrap())
            };
            let mut params = None;
            device.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: 48,
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut params),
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
            Ok(Self {
                vs_full: vs(s!("vs_full"))?,
                vs_rect: vs(s!("vs_rect"))?,
                ps_down: ps(s!("ps_down"))?,
                ps_blur: ps(s!("ps_blur"))?,
                ps_comp: ps(s!("ps_comp"))?,
                params: params.unwrap(),
                sampler: sampler.unwrap(),
                blend: blend.unwrap(),
                size: (0, 0),
                buffers: None,
            })
        }
    }

    fn ensure(&mut self, device: &ID3D11Device, width: u32, height: u32) -> Result<()> {
        if self.buffers.is_some() && self.size == (width, height) {
            return Ok(());
        }
        let make = |w: u32, h: u32, render: bool| -> Result<Target> {
            unsafe {
                let mut bind = D3D11_BIND_SHADER_RESOURCE.0 as u32;
                if render {
                    bind |= D3D11_BIND_RENDER_TARGET.0 as u32;
                }
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: w.max(1),
                    Height: h.max(1),
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: bind,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut texture = None;
                device.CreateTexture2D(&desc, None, Some(&mut texture))?;
                let texture = texture.unwrap();
                let mut srv = None;
                device.CreateShaderResourceView(&texture, None, Some(&mut srv))?;
                let mut rtv = None;
                if render {
                    device.CreateRenderTargetView(&texture, None, Some(&mut rtv))?;
                }
                Ok(Target { texture, rtv, srv: srv.unwrap() })
            }
        };
        let (sw, sh) = (width.div_ceil(SCALE), height.div_ceil(SCALE));
        self.buffers = Some([make(width, height, false)?, make(sw, sh, true)?, make(sw, sh, true)?]);
        self.size = (width, height);
        Ok(())
    }

    /// Blurs what `back` currently shows and pastes it into each glass rect on `target`.
    pub fn apply(
        &mut self,
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        back: &ID3D11Texture2D,
        target: &ID3D11RenderTargetView,
        width: u32,
        height: u32,
        rects: &[GlassRect],
    ) -> Result<()> {
        if rects.iter().all(|r| r.opacity <= 0.0 || r.x1 <= r.x0 || r.y1 <= r.y0) {
            return Ok(());
        }
        self.ensure(device, width, height)?;
        let [scene, small_a, small_b] = self.buffers.as_ref().unwrap();
        let (sw, sh) = (width.div_ceil(SCALE), height.div_ceil(SCALE));
        unsafe {
            ctx.CopyResource(&scene.texture, back);

            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.IASetInputLayout(None);
            ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            ctx.VSSetConstantBuffers(0, Some(&[Some(self.params.clone())]));
            ctx.PSSetConstantBuffers(0, Some(&[Some(self.params.clone())]));
            ctx.OMSetBlendState(None, None, 0xffff_ffff);
            ctx.RSSetViewports(Some(&[viewport(sw, sh)]));
            ctx.VSSetShader(&self.vs_full, None);

            let pass = |ps: &ID3D11PixelShader, src: &Target, dst: &Target, params: [f32; 12]| {
                ctx.OMSetRenderTargets(Some(&[dst.rtv.clone()]), None);
                ctx.UpdateSubresource(&self.params, 0, None, params.as_ptr().cast(), 0, 0);
                ctx.PSSetShader(ps, None);
                ctx.PSSetShaderResources(0, Some(&[Some(src.srv.clone())]));
                ctx.Draw(3, 0);
                ctx.PSSetShaderResources(0, Some(&[None]));
            };
            let (tw, th) = (1.0 / width as f32, 1.0 / height as f32);
            let (stw, sth) = (1.0 / sw as f32, 1.0 / sh as f32);
            pass(&self.ps_down, scene, small_a, [tw, th, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
            pass(&self.ps_blur, small_a, small_b, [stw, sth, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
            pass(&self.ps_blur, small_b, small_a, [stw, sth, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);

            ctx.OMSetRenderTargets(Some(&[Some(target.clone())]), None);
            ctx.RSSetViewports(Some(&[viewport(width, height)]));
            ctx.OMSetBlendState(&self.blend, None, 0xffff_ffff);
            ctx.VSSetShader(&self.vs_rect, None);
            ctx.PSSetShader(&self.ps_comp, None);
            ctx.PSSetShaderResources(0, Some(&[Some(small_a.srv.clone())]));
            for r in rects.iter().filter(|r| r.opacity > 0.0) {
                let params = [0.0, 0.0, 0.0, 0.0, r.x0, r.y0, r.x1, r.y1, width as f32, height as f32, r.radius, r.opacity];
                ctx.UpdateSubresource(&self.params, 0, None, params.as_ptr().cast(), 0, 0);
                ctx.Draw(6, 0);
            }
            ctx.PSSetShaderResources(0, Some(&[None]));
            ctx.OMSetBlendState(None, None, 0xffff_ffff);
        }
        Ok(())
    }
}

fn viewport(w: u32, h: u32) -> D3D11_VIEWPORT {
    D3D11_VIEWPORT { TopLeftX: 0.0, TopLeftY: 0.0, Width: w as f32, Height: h as f32, MinDepth: 0.0, MaxDepth: 1.0 }
}
