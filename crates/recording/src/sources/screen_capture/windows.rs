use crate::{
    AudioFrame, SetupCtx, output_pipeline,
    screen_capture::{
        CropBounds, ScreenCaptureConfig, ScreenCaptureFormat, cadence::FrameCadenceGate,
    },
};
use ::windows::Win32::Foundation::RECT;
use ::windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_CPU_ACCESS_READ,
    D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SUBRESOURCE_DATA, D3D11_TEX2D_VPIV,
    D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
    D3D11_VIDEO_COLOR, D3D11_VIDEO_COLOR_0, D3D11_VIDEO_COLOR_RGBA,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT,
    D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
    ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorInputView,
};
use ::windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_RATIONAL,
    DXGI_SAMPLE_DESC,
};
use ::windows::core::Interface as _;
use anyhow::anyhow;
use cap_media_info::{AudioInfo, VideoInfo};
use cap_timestamp::{PerformanceCounterTimestamp, Timestamp};
use cpal::traits::{DeviceTrait, HostTrait};
use futures::{
    FutureExt, StreamExt,
    channel::{mpsc, oneshot},
};
use scap_ffmpeg::*;
use scap_targets::{Display, DisplayId, Window, WindowId, bounds::PhysicalSize};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{self, AtomicBool, AtomicU32},
    },
    time::Duration,
};
use tokio_util::{future::FutureExt as _, sync::CancellationToken};
use tracing::*;

// const WINDOW_DURATION: Duration = Duration::from_secs(3);
// const LOG_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub struct Direct3DCapture;

impl Direct3DCapture {
    pub const PIXEL_FORMAT: scap_direct3d::PixelFormat = scap_direct3d::PixelFormat::R8G8B8A8Unorm;
}

impl ScreenCaptureFormat for Direct3DCapture {
    type VideoFormat = scap_direct3d::Frame;

    fn pixel_format() -> ffmpeg::format::Pixel {
        scap_direct3d::PixelFormat::R8G8B8A8Unorm.as_ffmpeg()
    }

    fn audio_info() -> AudioInfo {
        let host = cpal::default_host();
        let Some(output_device) = host.default_output_device() else {
            warn!("No default audio output device available, using fallback audio config");
            return AudioInfo::new(
                ffmpeg::format::Sample::F32(ffmpeg::format::sample::Type::Packed),
                48_000,
                2,
            )
            .expect("fallback audio config");
        };
        let Ok(supported_config) = output_device.default_output_config() else {
            warn!("Failed to get default output config, using fallback audio config");
            return AudioInfo::new(
                ffmpeg::format::Sample::F32(ffmpeg::format::sample::Type::Packed),
                48_000,
                2,
            )
            .expect("fallback audio config");
        };

        let mut info = AudioInfo::from_stream_config(&supported_config);
        let sample_format = info.sample_format;
        info.sample_format = match sample_format {
            ffmpeg::format::Sample::U8(_) => {
                ffmpeg::format::Sample::U8(ffmpeg::format::sample::Type::Packed)
            }
            ffmpeg::format::Sample::I16(_) => {
                ffmpeg::format::Sample::I16(ffmpeg::format::sample::Type::Packed)
            }
            ffmpeg::format::Sample::I32(_) => {
                ffmpeg::format::Sample::I32(ffmpeg::format::sample::Type::Packed)
            }
            ffmpeg::format::Sample::I64(_) => {
                ffmpeg::format::Sample::I64(ffmpeg::format::sample::Type::Packed)
            }
            ffmpeg::format::Sample::F32(_) => {
                ffmpeg::format::Sample::F32(ffmpeg::format::sample::Type::Packed)
            }
            ffmpeg::format::Sample::F64(_) => {
                ffmpeg::format::Sample::F64(ffmpeg::format::sample::Type::Packed)
            }
            other => other,
        };

        info
    }
}

pub enum ScreenFrame {
    Captured(scap_direct3d::Frame),
    Scaled(ScaledScreenFrame),
}

pub struct ScaledScreenFrame {
    texture: ID3D11Texture2D,
    pixels: ScaledPixels,
    width: u32,
    height: u32,
    pixel_format: scap_direct3d::PixelFormat,
}

unsafe impl Send for ScaledScreenFrame {}

enum ScaledPixels {
    Cpu(Vec<u8>),
    /// Scaled on the GPU; read back only when an encoder asks for pixels.
    Gpu(Arc<GpuReadback>),
}

impl ScreenFrame {
    pub fn texture(&self) -> &ID3D11Texture2D {
        match self {
            ScreenFrame::Captured(frame) => frame.texture(),
            ScreenFrame::Scaled(scaled) => &scaled.texture,
        }
    }

    pub fn width(&self) -> u32 {
        match self {
            ScreenFrame::Captured(frame) => frame.width(),
            ScreenFrame::Scaled(scaled) => scaled.width,
        }
    }

    pub fn height(&self) -> u32 {
        match self {
            ScreenFrame::Captured(frame) => frame.height(),
            ScreenFrame::Scaled(scaled) => scaled.height,
        }
    }

    pub fn as_ffmpeg(&self) -> Result<ffmpeg::frame::Video, ::windows::core::Error> {
        match self {
            ScreenFrame::Captured(frame) => {
                use scap_ffmpeg::AsFFmpeg;
                frame.as_ffmpeg()
            }
            ScreenFrame::Scaled(scaled) => {
                let ffmpeg_pixel = match scaled.pixel_format {
                    scap_direct3d::PixelFormat::R8G8B8A8Unorm => ffmpeg::format::Pixel::RGBA,
                    scap_direct3d::PixelFormat::B8G8R8A8Unorm => ffmpeg::format::Pixel::BGRA,
                };
                let mut ff_frame =
                    ffmpeg::frame::Video::new(ffmpeg_pixel, scaled.width, scaled.height);
                let row_length = (scaled.width * 4) as usize;
                match &scaled.pixels {
                    ScaledPixels::Cpu(pixel_data) => copy_rows(
                        pixel_data,
                        row_length,
                        &mut ff_frame,
                        row_length,
                        scaled.height,
                    ),
                    ScaledPixels::Gpu(readback) => readback.read(
                        &scaled.texture,
                        scaled.width,
                        scaled.height,
                        scaled.pixel_format,
                        &mut ff_frame,
                    )?,
                }

                Ok(ff_frame)
            }
        }
    }
}

fn copy_rows(
    src: &[u8],
    src_stride: usize,
    dest: &mut ffmpeg::frame::Video,
    row_length: usize,
    height: u32,
) {
    let dest_stride = dest.stride(0);
    let dest_bytes = dest.data_mut(0);
    for row in 0..height as usize {
        let src_start = row * src_stride;
        let dst_start = row * dest_stride;
        let copy_len = row_length.min(
            src.len()
                .saturating_sub(src_start)
                .min(dest_bytes.len().saturating_sub(dst_start)),
        );
        if copy_len > 0 {
            dest_bytes[dst_start..dst_start + copy_len]
                .copy_from_slice(&src[src_start..src_start + copy_len]);
        }
    }
}

fn dxgi_format(pixel_format: scap_direct3d::PixelFormat) -> DXGI_FORMAT {
    match pixel_format {
        scap_direct3d::PixelFormat::R8G8B8A8Unorm => DXGI_FORMAT_R8G8B8A8_UNORM,
        scap_direct3d::PixelFormat::B8G8R8A8Unorm => DXGI_FORMAT_B8G8R8A8_UNORM,
    }
}

/// Where `source` lands inside `target` when scaled to fit without
/// distortion, centred, as `(x, y, width, height)`.
fn letterbox_rect(source: (u32, u32), target: (u32, u32)) -> (u32, u32, u32, u32) {
    let (source_width, source_height) = (source.0.max(1) as u64, source.1.max(1) as u64);
    let (target_width, target_height) = (target.0 as u64, target.1 as u64);
    let (width, height) = if source_width * target_height >= source_height * target_width {
        let height = (source_height * target_width + source_width / 2) / source_width;
        (target_width, height.clamp(1, target_height.max(1)))
    } else {
        let width = (source_width * target_height + source_height / 2) / source_height;
        (width.clamp(1, target_width.max(1)), target_height)
    };
    (
        ((target_width - width) / 2) as u32,
        ((target_height - height) / 2) as u32,
        width as u32,
        height as u32,
    )
}

struct GpuReadback {
    d3d_context: ID3D11DeviceContext,
    d3d_device: ID3D11Device,
    staging: Mutex<Option<ID3D11Texture2D>>,
}

unsafe impl Send for GpuReadback {}
unsafe impl Sync for GpuReadback {}

impl GpuReadback {
    fn read(
        &self,
        texture: &ID3D11Texture2D,
        width: u32,
        height: u32,
        pixel_format: scap_direct3d::PixelFormat,
        dest: &mut ffmpeg::frame::Video,
    ) -> Result<(), ::windows::core::Error> {
        let mut staging = self
            .staging
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let staging = match staging.as_ref() {
            Some(texture) => texture.clone(),
            None => {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: dxgi_format(pixel_format),
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut created = None;
                unsafe {
                    self.d3d_device
                        .CreateTexture2D(&desc, None, Some(&mut created))?
                };
                let created = created.ok_or_else(::windows::core::Error::from_win32)?;
                *staging = Some(created.clone());
                created
            }
        };

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            self.d3d_context.CopyResource(&staging, texture);
            self.d3d_context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        }
        let pitch = mapped.RowPitch as usize;
        let bytes = unsafe {
            std::slice::from_raw_parts(mapped.pData.cast::<u8>(), pitch * height as usize)
        };
        copy_rows(bytes, pitch, dest, (width * 4) as usize, height);
        unsafe { self.d3d_context.Unmap(&staging, 0) };
        Ok(())
    }
}

/// Scales frames to the recording size with the GPU's video processor,
/// letterboxed so a resized window keeps its proportions.
struct GpuFrameScaler {
    source_width: u32,
    source_height: u32,
    target_width: u32,
    target_height: u32,
    pixel_format: scap_direct3d::PixelFormat,
    d3d_device: ID3D11Device,
    d3d_context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    input_texture: ID3D11Texture2D,
    input_view: ID3D11VideoProcessorInputView,
    readback: Arc<GpuReadback>,
}

unsafe impl Send for GpuFrameScaler {}

impl GpuFrameScaler {
    fn new(
        d3d_device: &ID3D11Device,
        d3d_context: &ID3D11DeviceContext,
        pixel_format: scap_direct3d::PixelFormat,
        source: (u32, u32),
        target: (u32, u32),
    ) -> Result<Self, ::windows::core::Error> {
        let format = dxgi_format(pixel_format);
        let video_device: ID3D11VideoDevice = d3d_device.cast()?;
        let video_context: ID3D11VideoContext = d3d_context.cast()?;

        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: 30,
                Denominator: 1,
            },
            InputWidth: source.0,
            InputHeight: source.1,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: 30,
                Denominator: 1,
            },
            OutputWidth: target.0,
            OutputHeight: target.1,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        let enumerator = unsafe { video_device.CreateVideoProcessorEnumerator(&content)? };
        let support = unsafe { enumerator.CheckVideoProcessorFormat(format)? };
        let needed = (D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0
            | D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0) as u32;
        if support & needed != needed {
            return Err(::windows::core::Error::new(
                ::windows::Win32::Foundation::E_NOTIMPL,
                "video processor cannot scale this pixel format",
            ));
        }
        let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0)? };

        let (x, y, width, height) = letterbox_rect(source, target);
        let dest_rect = RECT {
            left: x as i32,
            top: y as i32,
            right: (x + width) as i32,
            bottom: (y + height) as i32,
        };
        let black = D3D11_VIDEO_COLOR {
            Anonymous: D3D11_VIDEO_COLOR_0 {
                RGBA: D3D11_VIDEO_COLOR_RGBA {
                    R: 0.0,
                    G: 0.0,
                    B: 0.0,
                    A: 1.0,
                },
            },
        };
        let full_range_rgb = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
        unsafe {
            video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &full_range_rgb);
            video_context.VideoProcessorSetOutputColorSpace(&processor, &full_range_rgb);
            video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            video_context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            video_context.VideoProcessorSetOutputBackgroundColor(&processor, false, &black);
            video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dest_rect));
        }

        let input_desc = D3D11_TEXTURE2D_DESC {
            Width: source.0,
            Height: source.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut input_texture = None;
        unsafe { d3d_device.CreateTexture2D(&input_desc, None, Some(&mut input_texture))? };
        let input_texture = input_texture.ok_or_else(::windows::core::Error::from_win32)?;
        let input_view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let mut input_view = None;
        unsafe {
            video_device.CreateVideoProcessorInputView(
                &input_texture,
                &enumerator,
                &input_view_desc,
                Some(&mut input_view),
            )?
        };
        let input_view = input_view.ok_or_else(::windows::core::Error::from_win32)?;

        Ok(Self {
            source_width: source.0,
            source_height: source.1,
            target_width: target.0,
            target_height: target.1,
            pixel_format,
            d3d_device: d3d_device.clone(),
            d3d_context: d3d_context.clone(),
            video_device,
            video_context,
            enumerator,
            processor,
            input_texture,
            input_view,
            readback: Arc::new(GpuReadback {
                d3d_context: d3d_context.clone(),
                d3d_device: d3d_device.clone(),
                staging: Mutex::new(None),
            }),
        })
    }

    fn fits(&self, device: &ID3D11Device, width: u32, height: u32) -> bool {
        self.source_width == width && self.source_height == height && self.d3d_device == *device
    }

    /// A new texture per frame: queued frames must not see later ones.
    fn scale(&self, source: &ID3D11Texture2D) -> Result<ID3D11Texture2D, ::windows::core::Error> {
        let output_desc = D3D11_TEXTURE2D_DESC {
            Width: self.target_width,
            Height: self.target_height,
            MipLevels: 1,
            ArraySize: 1,
            Format: dxgi_format(self.pixel_format),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut output = None;
        unsafe {
            self.d3d_device
                .CreateTexture2D(&output_desc, None, Some(&mut output))?
        };
        let output = output.ok_or_else(::windows::core::Error::from_win32)?;
        let output_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut output_view = None;
        unsafe {
            self.video_device.CreateVideoProcessorOutputView(
                &output,
                &self.enumerator,
                &output_view_desc,
                Some(&mut output_view),
            )?
        };
        let output_view = output_view.ok_or_else(::windows::core::Error::from_win32)?;

        let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: std::mem::ManuallyDrop::new(Some(self.input_view.clone())),
            ..Default::default()
        }];
        let result = unsafe {
            self.d3d_context.CopyResource(&self.input_texture, source);
            self.video_context
                .VideoProcessorBlt(&self.processor, &output_view, 0, &streams)
        };
        unsafe { std::mem::ManuallyDrop::drop(&mut streams[0].pInputSurface) };
        result.map(|()| output)
    }
}

struct FrameScalerState {
    context: ffmpeg::software::scaling::Context,
    source_width: u32,
    source_height: u32,
}

unsafe impl Send for FrameScalerState {}

struct WindowsFrameScaler {
    target_width: u32,
    target_height: u32,
    pixel_format: scap_direct3d::PixelFormat,
    d3d_device: ID3D11Device,
    state: Option<FrameScalerState>,
    gpu: Option<GpuFrameScaler>,
    gpu_unavailable: bool,
}

impl WindowsFrameScaler {
    fn new(
        target_width: u32,
        target_height: u32,
        pixel_format: scap_direct3d::PixelFormat,
        d3d_device: ID3D11Device,
    ) -> Self {
        Self {
            target_width,
            target_height,
            pixel_format,
            d3d_device,
            state: None,
            gpu: None,
            gpu_unavailable: false,
        }
    }

    fn reset(&mut self) {
        self.state = None;
        self.gpu = None;
    }

    fn scale_on_gpu(
        &mut self,
        frame: &scap_direct3d::Frame,
    ) -> Result<ScreenFrame, ::windows::core::Error> {
        let (width, height) = (frame.width(), frame.height());
        if !self
            .gpu
            .as_ref()
            .is_some_and(|gpu| gpu.fits(frame.d3d_device(), width, height))
        {
            self.gpu = None;
            self.gpu = Some(GpuFrameScaler::new(
                frame.d3d_device(),
                frame.d3d_context(),
                self.pixel_format,
                (width, height),
                (self.target_width, self.target_height),
            )?);
        }
        let Some(gpu) = self.gpu.as_ref() else {
            return Err(::windows::core::Error::from_win32());
        };
        Ok(ScreenFrame::Scaled(ScaledScreenFrame {
            texture: gpu.scale(frame.texture())?,
            pixels: ScaledPixels::Gpu(gpu.readback.clone()),
            width: self.target_width,
            height: self.target_height,
            pixel_format: self.pixel_format,
        }))
    }

    fn scale_frame(&mut self, frame: &scap_direct3d::Frame) -> Option<ScreenFrame> {
        if !self.gpu_unavailable {
            match self.scale_on_gpu(frame) {
                Ok(scaled) => return Some(scaled),
                Err(error) => {
                    warn!(%error, "GPU frame scaling failed, scaling on the CPU");
                    self.gpu_unavailable = true;
                    self.gpu = None;
                }
            }
        }

        let src_width = frame.width();
        let src_height = frame.height();

        let needs_reinit = self
            .state
            .as_ref()
            .is_none_or(|s| s.source_width != src_width || s.source_height != src_height);

        if needs_reinit {
            let src_pixel = match self.pixel_format {
                scap_direct3d::PixelFormat::R8G8B8A8Unorm => ffmpeg::format::Pixel::RGBA,
                scap_direct3d::PixelFormat::B8G8R8A8Unorm => ffmpeg::format::Pixel::BGRA,
            };

            let context = ffmpeg::software::scaling::Context::get(
                src_pixel,
                src_width,
                src_height,
                src_pixel,
                self.target_width,
                self.target_height,
                ffmpeg::software::scaling::Flags::BILINEAR,
            )
            .ok()?;

            self.state = Some(FrameScalerState {
                context,
                source_width: src_width,
                source_height: src_height,
            });
        }

        let buffer = frame.as_buffer().ok()?;
        let src_data = buffer.data();
        let src_stride = buffer.stride() as usize;
        let row_length = (src_width * 4) as usize;

        let src_pixel = match self.pixel_format {
            scap_direct3d::PixelFormat::R8G8B8A8Unorm => ffmpeg::format::Pixel::RGBA,
            scap_direct3d::PixelFormat::B8G8R8A8Unorm => ffmpeg::format::Pixel::BGRA,
        };

        let mut src_frame = ffmpeg::frame::Video::new(src_pixel, src_width, src_height);
        let ff_stride = src_frame.stride(0);
        let ff_data = src_frame.data_mut(0);

        for row in 0..src_height as usize {
            let s_start = row * src_stride;
            let d_start = row * ff_stride;
            let copy_len = row_length.min(
                src_data
                    .len()
                    .saturating_sub(s_start)
                    .min(ff_data.len().saturating_sub(d_start)),
            );
            if copy_len > 0 {
                ff_data[d_start..d_start + copy_len]
                    .copy_from_slice(&src_data[s_start..s_start + copy_len]);
            }
        }

        drop(buffer);

        let state = self.state.as_mut()?;
        let mut dst_frame =
            ffmpeg::frame::Video::new(src_pixel, self.target_width, self.target_height);
        state.context.run(&src_frame, &mut dst_frame).ok()?;

        let dst_stride = dst_frame.stride(0);
        let dst_row_length = (self.target_width * 4) as usize;
        let total_bytes = dst_row_length * self.target_height as usize;
        let mut pixel_data = vec![0u8; total_bytes];
        let dst_data = dst_frame.data(0);

        for row in 0..self.target_height as usize {
            let s_start = row * dst_stride;
            let d_start = row * dst_row_length;
            let copy_len = dst_row_length.min(
                dst_data
                    .len()
                    .saturating_sub(s_start)
                    .min(pixel_data.len().saturating_sub(d_start)),
            );
            if copy_len > 0 {
                pixel_data[d_start..d_start + copy_len]
                    .copy_from_slice(&dst_data[s_start..s_start + copy_len]);
            }
        }

        let dxgi_format = match self.pixel_format {
            scap_direct3d::PixelFormat::R8G8B8A8Unorm => {
                ::windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM
            }
            scap_direct3d::PixelFormat::B8G8R8A8Unorm => {
                ::windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM
            }
        };

        let texture_desc = D3D11_TEXTURE2D_DESC {
            Width: self.target_width,
            Height: self.target_height,
            MipLevels: 1,
            ArraySize: 1,
            Format: dxgi_format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };

        let subresource_data = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixel_data.as_ptr() as *const _,
            SysMemPitch: dst_row_length as u32,
            SysMemSlicePitch: 0,
        };

        let texture = unsafe {
            let mut tex = None;
            self.d3d_device
                .CreateTexture2D(&texture_desc, Some(&subresource_data), Some(&mut tex))
                .ok()?;
            tex?
        };

        Some(ScreenFrame::Scaled(ScaledScreenFrame {
            texture,
            pixels: ScaledPixels::Cpu(pixel_data),
            width: self.target_width,
            height: self.target_height,
            pixel_format: self.pixel_format,
        }))
    }
}

pub struct VideoFrame {
    pub frame: ScreenFrame,
    pub timestamp: Timestamp,
}

impl output_pipeline::VideoFrame for VideoFrame {
    fn timestamp(&self) -> Timestamp {
        self.timestamp
    }
}

/// The size a window recording is encoded at: the window's own capture item,
/// floored to even. WGC delivers the window's frames at the item's size, which
/// differs from the window rect (invisible resize borders, odd dimensions), so
/// sizing the output from the rect sends every frame through the CPU scaler.
/// The odd row or column is trimmed on the GPU (`Settings::even_dimensions`),
/// which keeps the frames exactly this size.
pub fn window_capture_size(window: &WindowId) -> Option<PhysicalSize> {
    let size = Window::from_id_direct(window)?
        .raw_handle()
        .try_as_capture_item()
        .ok()?
        .Size()
        .ok()?;
    even_capture_size(size.Width, size.Height)
}

fn even_capture_size(width: i32, height: i32) -> Option<PhysicalSize> {
    let width = (width.max(0) as u32) & !1;
    let height = (height.max(0) as u32) & !1;
    (width > 0 && height > 0).then(|| PhysicalSize::new(width as f64, height as f64))
}

/// A window target captures the window's own GraphicsCaptureItem, so the crop
/// that carves the window out of the display is neither needed nor correct:
/// WGC already hands back just that window, and the crop would additionally
/// pin the recording to wherever the window started out.
fn crop_for_target(
    window: Option<&WindowId>,
    crop_bounds: Option<CropBounds>,
) -> Option<CropBounds> {
    match window {
        Some(_) => None,
        None => crop_bounds,
    }
}

impl ScreenCaptureConfig<Direct3DCapture> {
    pub async fn to_sources(
        &self,
    ) -> anyhow::Result<(VideoSourceConfig, Option<SystemAudioSourceConfig>)> {
        let crop_bounds = crop_for_target(self.config.window.as_ref(), self.config.crop_bounds);

        let mut settings = scap_direct3d::Settings {
            pixel_format: Direct3DCapture::PIXEL_FORMAT,
            crop: crop_bounds.map(|b| {
                let position = b.position();
                let size = b.size().map(|v| (v / 2.0).floor() * 2.0);

                let left = position.x().max(0.0) as u32;
                let top = position.y().max(0.0) as u32;
                let right = (position.x() + size.width()).max(0.0) as u32;
                let bottom = (position.y() + size.height()).max(0.0) as u32;

                D3D11_BOX {
                    left,
                    top,
                    right: right.max(left),
                    bottom: bottom.max(top),
                    front: 0,
                    back: 1,
                }
            }),
            // Matches `window_capture_size`, which the output is sized from.
            even_dimensions: self.config.window.is_some(),
            // Only a window target follows its item's size; display and area
            // recordings keep the pool they were created with.
            follow_item_size: self.config.window.is_some(),
            ..Default::default()
        };

        if let Ok(true) = scap_direct3d::Settings::can_is_border_required() {
            settings.is_border_required = Some(false);
        }

        if let Ok(true) = scap_direct3d::Settings::can_is_cursor_capture_enabled() {
            settings.is_cursor_capture_enabled = Some(self.config.show_cursor);
        }

        if let Ok(true) = scap_direct3d::Settings::can_min_update_interval() {
            settings.min_update_interval =
                Some(Duration::from_secs_f64(1.0 / self.config.fps as f64));
        }

        settings.fps = Some(self.config.fps);

        // Store the target's ID instead of GraphicsCaptureItem to avoid COM threading issues
        // The GraphicsCaptureItem will be created on the capture thread
        Ok((
            VideoSourceConfig {
                video_info: self.video_info,
                display_id: self.config.display.clone(),
                window_id: self.config.window.clone(),
                settings,
                show_cursor: self.config.show_cursor,
                d3d_device: self.d3d_device.clone(),
            },
            self.system_audio.then_some(SystemAudioSourceConfig),
        ))
    }
}

#[derive(thiserror::Error, Clone, Copy, Debug)]
pub enum VideoSourceError {
    #[error("Screen capture closed")]
    Closed,
}

pub struct VideoSourceConfig {
    video_info: VideoInfo,
    display_id: DisplayId,
    window_id: Option<WindowId>,
    settings: scap_direct3d::Settings,
    show_cursor: bool,
    pub d3d_device: ID3D11Device,
}
pub struct VideoSource {
    video_info: VideoInfo,
    ctrl_tx: std::sync::mpsc::SyncSender<VideoControl>,
    first_frame: Option<oneshot::Receiver<Result<(), String>>>,
}

type SharedFirstScreenFrameSender = Arc<Mutex<Option<oneshot::Sender<Result<(), String>>>>>;

#[derive(Clone)]
struct FirstScreenFrame(SharedFirstScreenFrameSender);

impl FirstScreenFrame {
    fn complete(&self, result: Result<(), String>) {
        if let Ok(mut sender) = self.0.lock()
            && let Some(sender) = sender.take()
        {
            let _ = sender.send(result);
        }
    }
}

async fn wait_for_first_screen_frame(
    receiver: oneshot::Receiver<Result<(), String>>,
    timeout: Duration,
) -> anyhow::Result<()> {
    tokio::time::timeout(timeout, receiver)
        .await
        .map_err(|_| anyhow!("Windows screen capture produced no accepted frame within 5s"))?
        .map_err(|_| anyhow!("Windows screen capture closed before its first frame"))?
        .map_err(anyhow::Error::msg)
}

enum VideoControl {
    Start(oneshot::Sender<anyhow::Result<()>>),
    Stop(oneshot::Sender<anyhow::Result<()>>),
    Restart,
    RecreateDevice,
}

const MAX_CAPTURE_RESTARTS: u32 = 3;
const RESTART_DELAY: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureClosureKind {
    DeviceRemoved { hresult: i32 },
    TargetLost,
    Transient,
}

fn classify_capture_closure(device: &ID3D11Device) -> CaptureClosureKind {
    unsafe {
        if let Err(e) = device.GetDeviceRemovedReason() {
            return CaptureClosureKind::DeviceRemoved {
                hresult: e.code().0,
            };
        }
    }
    CaptureClosureKind::TargetLost
}

#[derive(Debug, Clone)]
struct CaptureClosureEvent {
    kind: CaptureClosureKind,
    message: String,
}

struct CreateCapturerParams<'a> {
    display_id: &'a DisplayId,
    window_id: Option<&'a WindowId>,
    settings: &'a scap_direct3d::Settings,
    show_cursor: bool,
    d3d_device: &'a ID3D11Device,
    video_tx: &'a mpsc::Sender<VideoFrame>,
    video_frame_counter: &'a Arc<AtomicU32>,
    video_drop_counter: &'a Arc<AtomicU32>,
    /// Decimated by the cadence gate: expected on high-refresh monitors,
    /// tracked separately from drops so it never trips drop-rate health.
    video_decimated_counter: &'a Arc<AtomicU32>,
    /// Nominal frame interval in QPC hundred-nanosecond units; `None`
    /// disables rate capping.
    cadence_interval_hns: Option<i64>,
    expected_width: u32,
    expected_height: u32,
    frame_scaler: Arc<Mutex<WindowsFrameScaler>>,
    scaling_logged: Arc<AtomicBool>,
    scaled_frame_count: Arc<AtomicU32>,
    stall_health_tx: output_pipeline::HealthSender,
    first_frame: FirstScreenFrame,
}

/// Which Windows API records the screen. Windows Graphics Capture is tried
/// first; some PCs refuse it (policy, security software) while still allowing
/// Desktop Duplication, which records whole displays and areas but not single
/// windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureBackend {
    Graphics,
    Duplication,
}

/// The backend the Recording method setting (or `SAYPLAY_CAPTURE_BACKEND`)
/// forces, with no fallback to the other; `None` for Automatic.
fn capture_backend_override() -> Option<CaptureBackend> {
    match super::capture_method() {
        super::CaptureMethod::Automatic => None,
        super::CaptureMethod::GraphicsCapture => Some(CaptureBackend::Graphics),
        super::CaptureMethod::DesktopDuplication => Some(CaptureBackend::Duplication),
    }
}

/// Set when a screen capture since the last reset delivered frames with the
/// system cursor in them although it was asked to leave it out (Desktop
/// Duplication with a software cursor). One recording runs at a time; its
/// segments each have their own capturer, so this outlives them.
static CURSOR_IN_SCREEN_VIDEO: AtomicBool = AtomicBool::new(false);

/// Clears the flag `take_cursor_in_screen_video` reports; call as a
/// recording starts.
pub fn reset_cursor_in_screen_video() {
    CURSOR_IN_SCREEN_VIDEO.store(false, atomic::Ordering::Relaxed);
}

/// Whether the screen video recorded since `reset_cursor_in_screen_video`
/// shows the system cursor even though it was meant to be left out, so the
/// editor's own cursor would be drawn over it. Clears the flag.
pub fn take_cursor_in_screen_video() -> bool {
    CURSOR_IN_SCREEN_VIDEO.swap(false, atomic::Ordering::Relaxed)
}

enum ScreenCapturer {
    Graphics(scap_direct3d::Capturer),
    Duplication(scap_direct3d::DuplicationCapturer),
}

impl ScreenCapturer {
    fn start(&mut self) -> windows::core::Result<()> {
        match self {
            Self::Graphics(capturer) => capturer.start(),
            Self::Duplication(capturer) => capturer.start(),
        }
    }

    fn stop(&mut self) -> windows::core::Result<()> {
        match self {
            Self::Graphics(capturer) => capturer.stop(),
            Self::Duplication(capturer) => {
                let result = capturer.stop();
                Self::note_cursor_in_image(capturer);
                result
            }
        }
    }

    fn note_cursor_in_image(capturer: &scap_direct3d::DuplicationCapturer) {
        if capturer.cursor_in_image() {
            CURSOR_IN_SCREEN_VIDEO.store(true, atomic::Ordering::Relaxed);
        }
    }
}

impl Drop for ScreenCapturer {
    fn drop(&mut self) {
        if let Self::Duplication(capturer) = self {
            let _ = capturer.stop();
            Self::note_cursor_in_image(capturer);
        }
    }
}

fn is_access_denied(error: &windows::core::Error) -> bool {
    error.code() == windows::Win32::Foundation::E_ACCESSDENIED
}

const WINDOW_CAPTURE_DENIED: &str = "Windows doesn't allow SayPlay to record a single window on this computer. Choose Full screen or Area instead.";

/// Creates the capturer for `backend`. When `allow_fallback` is set and
/// Windows Graphics Capture fails, Desktop Duplication is used instead and
/// `backend` switches to it, so later restarts go straight there.
fn create_screen_capturer(
    params: &CreateCapturerParams,
    error_tx: &mpsc::Sender<CaptureClosureEvent>,
    backend: &mut CaptureBackend,
    allow_fallback: bool,
) -> anyhow::Result<ScreenCapturer> {
    let graphics_error = match *backend {
        CaptureBackend::Duplication => None,
        CaptureBackend::Graphics => match create_d3d_capturer(params, error_tx) {
            Ok(capturer) => return Ok(ScreenCapturer::Graphics(capturer)),
            Err(error) if allow_fallback => {
                warn!(error = %error, "Windows Graphics Capture unavailable, switching to Desktop Duplication");
                Some(error)
            }
            Err(error) => return Err(error),
        },
    };
    *backend = CaptureBackend::Duplication;
    create_duplication_capturer(params, error_tx)
        .map(ScreenCapturer::Duplication)
        .map_err(|error| combine_capture_errors(graphics_error, error))
}

/// Starts `capturer`, moving to Desktop Duplication like
/// `create_screen_capturer` when Windows Graphics Capture refuses to start.
fn start_screen_capturer(
    capturer: &mut ScreenCapturer,
    params: &CreateCapturerParams,
    error_tx: &mpsc::Sender<CaptureClosureEvent>,
    backend: &mut CaptureBackend,
    allow_fallback: bool,
) -> anyhow::Result<()> {
    let error = match capturer.start() {
        Ok(()) => {
            super::note_capture_api(match capturer {
                ScreenCapturer::Graphics(_) => super::CaptureApi::GraphicsCapture,
                ScreenCapturer::Duplication(_) => super::CaptureApi::DesktopDuplication,
            });
            return Ok(());
        }
        Err(error) => error,
    };
    if !allow_fallback || !matches!(capturer, ScreenCapturer::Graphics(_)) {
        return Err(start_error(params, error));
    }
    warn!(error = %error, "Windows Graphics Capture failed to start, switching to Desktop Duplication");
    let _ = capturer.stop();
    let graphics_error = start_error(params, error);
    *backend = CaptureBackend::Duplication;
    let mut duplication = create_duplication_capturer(params, error_tx)
        .map_err(|error| combine_capture_errors(Some(graphics_error), error))?;
    duplication
        .start()
        .map_err(|error| anyhow!("Desktop Duplication failed to start: {error}"))?;
    *capturer = ScreenCapturer::Duplication(duplication);
    super::note_capture_api(super::CaptureApi::DesktopDuplication);
    Ok(())
}

fn start_error(params: &CreateCapturerParams, error: windows::core::Error) -> anyhow::Error {
    if params.window_id.is_some() && is_access_denied(&error) {
        anyhow!("{WINDOW_CAPTURE_DENIED} ({error})")
    } else {
        anyhow!("{error}")
    }
}

fn combine_capture_errors(
    graphics_error: Option<anyhow::Error>,
    duplication_error: anyhow::Error,
) -> anyhow::Error {
    match graphics_error {
        Some(graphics_error) => anyhow!(
            "{graphics_error:#} Desktop Duplication could not record either: {duplication_error:#}"
        ),
        None => duplication_error,
    }
}

fn create_duplication_capturer(
    params: &CreateCapturerParams,
    error_tx: &mpsc::Sender<CaptureClosureEvent>,
) -> anyhow::Result<scap_direct3d::DuplicationCapturer> {
    if params.window_id.is_some() {
        return Err(anyhow!(WINDOW_CAPTURE_DENIED));
    }
    let monitor = Display::from_id(params.display_id)
        .ok_or_else(|| anyhow!("Display not found for ID: {:?}", params.display_id))?
        .raw_handle()
        .inner();
    let mut settings = params.settings.clone();
    // WGC leaves this unset where Windows lacks the switch; Desktop
    // Duplication always honours the recording's choice.
    settings.is_cursor_capture_enabled = Some(params.show_cursor);
    let capturer = scap_direct3d::DuplicationCapturer::new(
        monitor,
        settings,
        frame_callback(params),
        closed_callback(params, error_tx),
        Some(params.d3d_device.clone()),
    )
    .map_err(|error| anyhow!("Desktop Duplication: {error}"))?;
    info!(path = ?capturer.path(), "Windows screen capture using Desktop Duplication");
    Ok(capturer)
}

fn create_d3d_capturer(
    params: &CreateCapturerParams,
    error_tx: &mpsc::Sender<CaptureClosureEvent>,
) -> anyhow::Result<scap_direct3d::Capturer> {
    let capture_item = match params.window_id {
        // Resolve the handle directly: `from_id` searches `list()`, which
        // skips minimized windows, so a target minimized between selection
        // and capture setup would fail to start despite still existing.
        Some(window_id) => Window::from_id_direct(window_id)
            .ok_or_else(|| anyhow!("Window not found for ID: {:?}", window_id))?
            .raw_handle()
            .try_as_capture_item()
            .map_err(|e| {
                if is_access_denied(&e) {
                    anyhow!("{WINDOW_CAPTURE_DENIED} ({e})")
                } else {
                    anyhow!("Failed to create window GraphicsCaptureItem: {}", e)
                }
            })?,
        None => Display::from_id(params.display_id)
            .ok_or_else(|| anyhow!("Display not found for ID: {:?}", params.display_id))?
            .raw_handle()
            .try_as_capture_item()
            .map_err(|e| anyhow!("Failed to create GraphicsCaptureItem: {}", e))?,
    };

    let capturer = scap_direct3d::Capturer::new(
        capture_item,
        params.settings.clone(),
        frame_callback(params),
        closed_callback(params, error_tx),
        Some(params.d3d_device.clone()),
    )
    .map_err(|error| match &error {
        scap_direct3d::NewCapturerError::CaptureSession(inner) if is_access_denied(inner) => {
            if params.window_id.is_some() {
                anyhow!("{WINDOW_CAPTURE_DENIED} ({error})")
            } else {
                anyhow!(
                    "Windows denied SayPlay access to screen capture. Check that screen capture is allowed for desktop apps in Windows privacy settings and that no security software is blocking it ({error})"
                )
            }
        }
        _ => anyhow!("{error}"),
    })?;
    info!("Windows screen capture using Windows Graphics Capture");
    Ok(capturer)
}

fn frame_callback(
    params: &CreateCapturerParams,
) -> impl FnMut(scap_direct3d::Frame) -> windows::core::Result<()> + Send + 'static {
    let video_frame_counter = params.video_frame_counter.clone();
    let video_drop_counter = params.video_drop_counter.clone();
    let video_decimated_counter = params.video_decimated_counter.clone();
    let mut cadence_gate = params.cadence_interval_hns.map(FrameCadenceGate::new);
    let mut tx = params.video_tx.clone();
    let expected_width = params.expected_width;
    let expected_height = params.expected_height;
    let frame_scaler = params.frame_scaler.clone();
    let scaling_logged = params.scaling_logged.clone();
    let scaled_frame_count = params.scaled_frame_count.clone();
    let stall_health_tx = params.stall_health_tx.clone();
    let first_frame = params.first_frame.clone();
    move |frame| {
        let result = (|| {
            let capture_time = frame.capture_time();
            if frame.width() == 0 || frame.height() == 0 {
                return Err(windows::core::Error::new(
                    windows::Win32::Foundation::E_INVALIDARG,
                    "Empty screen frame",
                ));
            }

            // WGC delivers a frame per screen update — up to the monitor
            // refresh rate on systems without MinUpdateInterval support —
            // so cap delivery at the nominal rate before any conversion
            // or channel work.
            if let Some(gate) = cadence_gate.as_mut()
                && !gate.admit(capture_time)
            {
                video_decimated_counter.fetch_add(1, atomic::Ordering::Relaxed);
                return Ok(());
            }

            let timestamp = Timestamp::PerformanceCounter(PerformanceCounterTimestamp::from_100ns(
                capture_time,
            ));

            let frame_width = frame.width();
            let frame_height = frame.height();

            let screen_frame = if frame_width != expected_width || frame_height != expected_height {
                let Ok(mut scaler_guard) = frame_scaler.lock() else {
                    video_drop_counter.fetch_add(1, atomic::Ordering::Relaxed);
                    return Ok(());
                };

                if !scaling_logged.load(atomic::Ordering::Relaxed) {
                    info!(
                        expected_width,
                        expected_height,
                        frame_width,
                        frame_height,
                        "Display resolution changed, scaling frames to match original dimensions"
                    );
                    scaling_logged.store(true, atomic::Ordering::Relaxed);
                }

                match scaler_guard.scale_frame(&frame) {
                    Some(scaled) => {
                        let count = scaled_frame_count.fetch_add(1, atomic::Ordering::Relaxed) + 1;
                        if count.is_multiple_of(300) {
                            debug!(scaled_frames = count, "Scaling frames");
                        }
                        scaled
                    }
                    None => {
                        video_drop_counter.fetch_add(1, atomic::Ordering::Relaxed);
                        return Ok(());
                    }
                }
            } else {
                if scaling_logged.swap(false, atomic::Ordering::Relaxed) {
                    let count = scaled_frame_count.swap(0, atomic::Ordering::Relaxed);
                    info!(
                        scaled_frames = count,
                        "Display dimensions restored, resuming direct capture"
                    );
                    if let Ok(mut guard) = frame_scaler.lock() {
                        guard.reset();
                    }
                }
                ScreenFrame::Captured(frame)
            };

            match output_pipeline::send_with_stall_budget_futures(
                &mut tx,
                VideoFrame {
                    frame: screen_frame,
                    timestamp,
                },
                "screen-video",
                &stall_health_tx,
            ) {
                output_pipeline::StallSendOutcome::Sent => {
                    video_frame_counter.fetch_add(1, atomic::Ordering::Relaxed);
                    first_frame.complete(Ok(()));
                }
                output_pipeline::StallSendOutcome::StalledAndDropped { .. }
                | output_pipeline::StallSendOutcome::Disconnected => {
                    video_drop_counter.fetch_add(1, atomic::Ordering::Relaxed);
                }
            }
            Ok(())
        })();
        if let Err(error) = &result {
            first_frame.complete(Err(format!("Windows first screen frame failed: {error}")));
        }
        result
    }
}

fn closed_callback(
    params: &CreateCapturerParams,
    error_tx: &mpsc::Sender<CaptureClosureEvent>,
) -> impl FnMut() -> windows::core::Result<()> + Send + 'static {
    let first_frame = params.first_frame.clone();
    let mut err_tx = error_tx.clone();
    let device_for_callback = params.d3d_device.clone();
    move || {
        let kind = classify_capture_closure(&device_for_callback);
        let message = match kind {
            CaptureClosureKind::DeviceRemoved { hresult } => {
                format!("d3d11 device removed (hresult=0x{hresult:08x})")
            }
            CaptureClosureKind::TargetLost => "capture target lost".to_string(),
            CaptureClosureKind::Transient => "capture closed".to_string(),
        };
        first_frame.complete(Err(message.clone()));
        drop(err_tx.try_send(CaptureClosureEvent { kind, message }));
        Ok(())
    }
}

impl output_pipeline::VideoSource for VideoSource {
    type Config = VideoSourceConfig;
    type Frame = VideoFrame;

    async fn setup(
        VideoSourceConfig {
            video_info,
            display_id,
            window_id,
            settings,
            show_cursor,
            d3d_device,
        }: Self::Config,
        video_tx: mpsc::Sender<Self::Frame>,
        ctx: &mut output_pipeline::SetupCtx,
    ) -> anyhow::Result<Self>
    where
        Self: Sized,
    {
        let (error_tx, mut error_rx) = mpsc::channel::<CaptureClosureEvent>(4);
        let (ctrl_tx, ctrl_rx) = std::sync::mpsc::sync_channel::<VideoControl>(4);
        let monitor_ctrl_tx = ctrl_tx.clone();

        let (first_tx, first_rx) = oneshot::channel();
        let first_frame = FirstScreenFrame(Arc::new(Mutex::new(Some(first_tx))));
        let tokio_rt = tokio::runtime::Handle::current();
        let restart_counter: Arc<AtomicU32> = Arc::new(AtomicU32::new(0));

        let expected_width = video_info.width;
        let expected_height = video_info.height;
        let frame_scaler = Arc::new(Mutex::new(WindowsFrameScaler::new(
            expected_width,
            expected_height,
            Direct3DCapture::PIXEL_FORMAT,
            d3d_device.clone(),
        )));
        let scaling_logged: Arc<AtomicBool> = Arc::new(AtomicBool::new(false));
        let scaled_frame_count: Arc<AtomicU32> = Arc::new(AtomicU32::new(0));

        // Belt-and-braces alongside WGC's MinUpdateInterval: on systems where
        // that API is unsupported (or silently ineffective) the gate keeps
        // high-refresh monitors from recording far more frames than the
        // nominal rate. For sources at or below nominal it admits everything.
        let cadence_interval_hns = if std::env::var("CAP_DISABLE_CAPTURE_CADENCE").is_ok() {
            info!("Capture cadence gate disabled via CAP_DISABLE_CAPTURE_CADENCE");
            None
        } else {
            let fps = video_info.fps();
            (fps > 0).then(|| 10_000_000i64 / fps as i64)
        };

        let stats_health_tx = ctx.health_tx().clone();
        ctx.tasks().spawn_thread("d3d-capture-thread", {
            let restart_counter = restart_counter.clone();
            let frame_scaler = frame_scaler.clone();
            let scaling_logged = scaling_logged.clone();
            let scaled_frame_count = scaled_frame_count.clone();
            let stats_health_tx = stats_health_tx.clone();
            move || {
                cap_mediafoundation_utils::thread_init();

                let video_frame_counter: Arc<AtomicU32> = Arc::new(AtomicU32::new(0));
                let video_drop_counter: Arc<AtomicU32> = Arc::new(AtomicU32::new(0));
                let video_decimated_counter: Arc<AtomicU32> = Arc::new(AtomicU32::new(0));
                let cancel_token = CancellationToken::new();
                let mut error_tx = error_tx;
                let mut d3d_device = d3d_device;

                let backend_override = capture_backend_override();
                if let Some(backend) = backend_override {
                    info!(?backend, "Windows capture backend forced by the Recording method setting");
                }
                // Desktop Duplication can't isolate a window, and a forced
                // backend is never swapped for the other.
                let allow_fallback = backend_override.is_none() && window_id.is_none();
                let mut backend = match (backend_override, &window_id) {
                    (Some(CaptureBackend::Duplication), None) => CaptureBackend::Duplication,
                    _ => CaptureBackend::Graphics,
                };

                macro_rules! build_params {
                    ($device:expr) => {
                        CreateCapturerParams {
                            display_id: &display_id,
                            window_id: window_id.as_ref(),
                            settings: &settings,
                            show_cursor,
                            d3d_device: $device,
                            video_tx: &video_tx,
                            video_frame_counter: &video_frame_counter,
                            video_drop_counter: &video_drop_counter,
                            video_decimated_counter: &video_decimated_counter,
                            cadence_interval_hns,
                            expected_width,
                            expected_height,
                            frame_scaler: frame_scaler.clone(),
                            scaling_logged: scaling_logged.clone(),
                            scaled_frame_count: scaled_frame_count.clone(),
                            stall_health_tx: stats_health_tx.clone(),
                            first_frame: first_frame.clone(),
                        }
                    };
                }

                let mut capturer = match create_screen_capturer(
                    &build_params!(&d3d_device),
                    &error_tx,
                    &mut backend,
                    allow_fallback,
                ) {
                    Ok(c) => {
                        trace!("D3D capturer created successfully");
                        Some(c)
                    }
                    Err(e) => {
                        error!("Failed to create D3D capturer: {}", e);
                        // `start` reads why from here: its reply channel only
                        // says the thread is gone.
                        first_frame.complete(Err(format!("{e:#}")));
                        return Err(e);
                    }
                };

                let Ok(VideoControl::Start(reply)) = ctrl_rx.recv() else {
                    error!("Failed to receive Start control message - channel disconnected");
                    return Err(anyhow!("Control channel disconnected before Start"));
                };

                tokio_rt.spawn(
                    {
                        let video_frame_counter = video_frame_counter.clone();
                        let video_drop_counter = video_drop_counter.clone();
                        let video_decimated_counter = video_decimated_counter.clone();
                        let restart_counter = restart_counter.clone();
                        let scaled_frame_count = scaled_frame_count.clone();
                        let stats_health_tx = stats_health_tx.clone();
                        async move {
                            loop {
                                tokio::time::sleep(Duration::from_secs(5)).await;
                                let captured = video_frame_counter.load(atomic::Ordering::Relaxed);
                                let dropped = video_drop_counter.load(atomic::Ordering::Relaxed);
                                let decimated =
                                    video_decimated_counter.load(atomic::Ordering::Relaxed);
                                let restarts = restart_counter.load(atomic::Ordering::Relaxed);
                                let scaled = scaled_frame_count.load(atomic::Ordering::Relaxed);
                                // Decimated frames are the cadence gate doing
                                // its job on a high-refresh monitor, not a
                                // health problem; keep them out of drop rate.
                                let total = captured + dropped;
                                if dropped > 0 || restarts > 0 || scaled > 0 {
                                    let drop_pct = if total > 0 {
                                        100.0 * dropped as f64 / total as f64
                                    } else {
                                        0.0
                                    };
                                    warn!(
                                        captured = captured,
                                        dropped = dropped,
                                        drop_pct = format!("{:.1}%", drop_pct),
                                        decimated = decimated,
                                        restarts = restarts,
                                        scaled_frames = scaled,
                                        "Screen capture stats"
                                    );
                                    if drop_pct > 5.0 {
                                        output_pipeline::emit_health(
                                            &stats_health_tx,
                                            output_pipeline::PipelineHealthEvent::FrameDropRateHigh {
                                                source: "screen-video".to_string(),
                                                rate_pct: drop_pct,
                                            },
                                        );
                                    }
                                } else {
                                    debug!(
                                        captured = captured,
                                        decimated = decimated,
                                        "Screen capture frames"
                                    );
                                }
                            }
                        }
                    }
                    .with_cancellation_token_owned(cancel_token.clone())
                    .in_current_span(),
                );
                let drop_guard = cancel_token.drop_guard();

                trace!("Starting D3D capturer");
                let start_result = capturer
                    .as_mut()
                    .map(|c| {
                        start_screen_capturer(
                            c,
                            &build_params!(&d3d_device),
                            &error_tx,
                            &mut backend,
                            allow_fallback,
                        )
                    })
                    .unwrap_or(Err(anyhow!("No capturer available")));
                if let Err(ref e) = start_result {
                    error!("Failed to start D3D capturer: {}", e);
                }
                if reply.send(start_result).is_err() {
                    error!("Failed to send start result - receiver dropped");
                    return Ok(());
                }

                loop {
                    match ctrl_rx.recv() {
                        Ok(VideoControl::Stop(reply)) => {
                            if let Some(mut cap) = capturer.take() {
                                let _ = reply.send(cap.stop().map_err(Into::into));
                            } else {
                                let _ = reply.send(Ok(()));
                            }
                            break;
                        }
                        Ok(VideoControl::RecreateDevice) => {
                            warn!("Recreating D3D device after device-lost");
                            if let Some(mut old) = capturer.take() {
                                let _ = old.stop();
                                drop(old);
                            }
                            match crate::capture_pipeline::create_d3d_device() {
                                Ok(new_device) => {
                                    info!("Recreated D3D device after device-lost");
                                    d3d_device = new_device;
                                }
                                Err(e) => {
                                    error!(error = %e, "Failed to recreate D3D device");
                                    let _ = error_tx.try_send(CaptureClosureEvent {
                                        kind: CaptureClosureKind::Transient,
                                        message: format!("recreate_device_failed: {e}"),
                                    });
                                    continue;
                                }
                            }
                            match create_screen_capturer(
                                &build_params!(&d3d_device),
                                &error_tx,
                                &mut backend,
                                allow_fallback,
                            ) {
                                Ok(mut new_cap) => match start_screen_capturer(
                                    &mut new_cap,
                                    &build_params!(&d3d_device),
                                    &error_tx,
                                    &mut backend,
                                    allow_fallback,
                                ) {
                                    Ok(()) => {
                                        info!(
                                            "Windows screen capture resumed after device recreation"
                                        );
                                        output_pipeline::emit_health(
                                            &stats_health_tx,
                                            output_pipeline::PipelineHealthEvent::SourceRestarted,
                                        );
                                        capturer = Some(new_cap);
                                    }
                                    Err(e) => {
                                        warn!(error = %e, "Failed to start capturer after device recreation");
                                        let _ = error_tx.try_send(CaptureClosureEvent {
                                            kind: CaptureClosureKind::Transient,
                                            message: format!("recreate_start_failed: {e}"),
                                        });
                                    }
                                },
                                Err(e) => {
                                    warn!(error = %e, "Failed to recreate capturer after device recreation");
                                    let _ = error_tx.try_send(CaptureClosureEvent {
                                        kind: CaptureClosureKind::Transient,
                                        message: format!("recreate_capturer_failed: {e}"),
                                    });
                                }
                            }
                        }
                        Ok(VideoControl::Restart) => {
                            info!("Restarting Windows screen capture");
                            output_pipeline::emit_health(
                                &stats_health_tx,
                                output_pipeline::PipelineHealthEvent::SourceRestarting,
                            );
                            if let Some(mut old) = capturer.take() {
                                let _ = old.stop();
                                drop(old);
                            }

                            match create_screen_capturer(
                                &build_params!(&d3d_device),
                                &error_tx,
                                &mut backend,
                                allow_fallback,
                            ) {
                                Ok(mut new_cap) => match start_screen_capturer(
                                    &mut new_cap,
                                    &build_params!(&d3d_device),
                                    &error_tx,
                                    &mut backend,
                                    allow_fallback,
                                ) {
                                    Ok(()) => {
                                        let count = restart_counter
                                            .fetch_add(1, atomic::Ordering::Relaxed)
                                            + 1;
                                        info!(
                                            restart_count = count,
                                            "Windows screen capture restarted successfully"
                                        );
                                        output_pipeline::emit_health(
                                            &stats_health_tx,
                                            output_pipeline::PipelineHealthEvent::SourceRestarted,
                                        );
                                        capturer = Some(new_cap);
                                    }
                                    Err(e) => {
                                        warn!(error = %e, "Failed to start restarted capturer");
                                        let _ = error_tx.try_send(CaptureClosureEvent {
                                            kind: CaptureClosureKind::Transient,
                                            message: format!("restart_start_failed: {e}"),
                                        });
                                    }
                                },
                                Err(e) => {
                                    warn!(error = %e, "Failed to recreate capturer");
                                    let _ = error_tx.try_send(CaptureClosureEvent {
                                        kind: CaptureClosureKind::Transient,
                                        message: format!("restart_create_failed: {e}"),
                                    });
                                }
                            }
                        }
                        Ok(VideoControl::Start(_)) => {}
                        Err(_) => break,
                    }
                }

                drop(drop_guard);

                Ok(())
            }
        });

        let monitor_health_tx = ctx.health_tx().clone();
        ctx.tasks().spawn("d3d-capture", async move {
            let mut restart_count = 0u32;

            while let Some(event) = error_rx.next().await {
                let is_device_lost = matches!(event.kind, CaptureClosureKind::DeviceRemoved { .. });
                match event.kind {
                    CaptureClosureKind::DeviceRemoved { hresult } => {
                        error!(
                            hresult = format!("0x{:08x}", hresult),
                            message = %event.message,
                            "Windows D3D device removed"
                        );
                        output_pipeline::emit_health(
                            &monitor_health_tx,
                            output_pipeline::PipelineHealthEvent::DeviceLost {
                                subsystem: "d3d11".to_string(),
                            },
                        );
                    }
                    CaptureClosureKind::TargetLost => {
                        warn!(message = %event.message, "Windows capture target lost");
                        output_pipeline::emit_health(
                            &monitor_health_tx,
                            output_pipeline::PipelineHealthEvent::CaptureTargetLost {
                                target: "display".to_string(),
                            },
                        );
                        return Err(anyhow!("Windows capture target lost: {}", event.message));
                    }
                    CaptureClosureKind::Transient => {}
                }

                if restart_count < MAX_CAPTURE_RESTARTS {
                    restart_count += 1;
                    warn!(
                        restart_count,
                        max_restarts = MAX_CAPTURE_RESTARTS,
                        message = %event.message,
                        "Windows capture interrupted, attempting restart"
                    );
                    tokio::time::sleep(RESTART_DELAY).await;
                    let control = if is_device_lost {
                        VideoControl::RecreateDevice
                    } else {
                        VideoControl::Restart
                    };
                    if monitor_ctrl_tx.try_send(control).is_err() {
                        return Err(anyhow!("Failed to send restart signal to capture thread"));
                    }
                    continue;
                }

                return Err(anyhow!(
                    "Windows screen capture failed after {} restart attempts: {}",
                    MAX_CAPTURE_RESTARTS,
                    event.message
                ));
            }

            Ok(())
        });

        Ok(Self {
            video_info,
            ctrl_tx,
            first_frame: Some(first_rx),
        })
    }

    fn video_info(&self) -> VideoInfo {
        self.video_info
    }

    fn start(&mut self) -> futures::future::BoxFuture<'_, anyhow::Result<()>> {
        let (tx, rx) = oneshot::channel();
        let _ = self.ctrl_tx.send(VideoControl::Start(tx));

        let first_frame = self.first_frame.take();
        async move {
            tokio::time::timeout(Duration::from_secs(5), async move {
                let first_frame =
                    first_frame.ok_or_else(|| anyhow!("Windows screen source already started"))?;
                match rx.await {
                    Ok(started) => started?,
                    Err(_) => {
                        return Err(match first_frame.await {
                            Ok(Err(reason)) => anyhow!(reason),
                            _ => anyhow!("Windows screen capture stopped before it started"),
                        });
                    }
                }
                wait_for_first_screen_frame(first_frame, Duration::from_secs(5)).await
            })
            .await
            .map_err(|_| {
                anyhow!("Windows screen startup did not acknowledge an accepted frame within 5s")
            })?
        }
        .boxed()
    }

    fn stop(&mut self) -> futures::future::BoxFuture<'_, anyhow::Result<()>> {
        let (tx, rx) = oneshot::channel();
        let _ = self.ctrl_tx.send(VideoControl::Stop(tx));

        async {
            rx.await??;
            Ok(())
        }
        .boxed()
    }
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum StartCapturingError {
    #[error("AlreadyCapturing")]
    AlreadyCapturing,
    #[error("CreateCapturer/{0}")]
    CreateCapturer(scap_direct3d::NewCapturerError),
    #[error("StartCapturer/{0}")]
    StartCapturer(::windows::core::Error),
}

const DEVICE_POLL_INTERVAL: Duration = Duration::from_secs(2);
const SILENCE_CHUNK_DURATION: Duration = Duration::from_millis(20);
const SILENCE_CHUNKS_ON_SWITCH: usize = 5;

pub struct SystemAudioSourceConfig;

struct CapturerState {
    capturer: Option<scap_cpal::Capturer>,
    is_started: bool,
    device_name: String,
}

pub struct SystemAudioSource {
    state: Arc<std::sync::Mutex<CapturerState>>,
    cancel_token: CancellationToken,
    audio_info: AudioInfo,
}

struct SystemAudioResampler {
    context: ffmpeg::software::resampling::Context,
}

impl SystemAudioResampler {
    fn create(source_info: &AudioInfo, target_info: &AudioInfo) -> Option<Self> {
        // The capture frames come from `scap_ffmpeg::DataExt::as_ffmpeg`, which tags
        // them with `ChannelLayout::default(channels)`. swr revalidates each frame's
        // layout against the context and silently drops it on a mismatch, so the
        // context must use the same `default` layout — the named `channel_layout()`
        // masks diverge for 3/4/5/6-channel devices (e.g. a 5.1 loopback output) and
        // would silence system audio entirely.
        let source_layout = source_info.packed_channel_layout();
        let context = ffmpeg::software::resampler(
            (
                source_info.sample_format,
                source_layout,
                source_info.sample_rate,
            ),
            (
                target_info.sample_format,
                target_info.channel_layout(),
                target_info.sample_rate,
            ),
        )
        .ok()?;
        Some(Self { context })
    }

    fn resample(
        &mut self,
        input: ffmpeg::frame::Audio,
        timestamp: Timestamp,
    ) -> Option<AudioFrame> {
        let input_samples = input.samples();
        let src_rate = self.context.input().rate.max(1) as u64;
        let target = *self.context.output();
        let dst_rate = target.rate.max(1) as u64;

        let pending_output_samples = self
            .context
            .delay()
            .map(|d| d.output.max(0) as u64)
            .unwrap_or(0);
        let resampled_from_input = (input_samples as u64)
            .saturating_mul(dst_rate)
            .div_ceil(src_rate);
        let capacity = pending_output_samples
            .saturating_add(resampled_from_input)
            .saturating_add(16)
            .min(i32::MAX as u64) as usize;

        let mut output = ffmpeg::frame::Audio::new(target.format, capacity, target.channel_layout);
        self.context.run(&input, &mut output).ok()?;
        if output.samples() == 0 {
            return None;
        }
        // Use the input frame's capture timestamp directly (no resampler-delay offset):
        // the muxer reconciles the timeline via capture timestamps + sample counts, and
        // subtracting the swr delay makes resampled frames overlap, causing the muxer to
        // drop ~0.8s of audio up front (see the mic path for the same fix).
        Some(AudioFrame::new(output, timestamp))
    }
}

fn get_current_device_name() -> String {
    let host = cpal::default_host();
    host.default_output_device()
        .and_then(|d| d.name().ok())
        .unwrap_or_default()
}

fn create_silence_frame(info: &AudioInfo, sample_count: usize) -> ffmpeg::frame::Audio {
    let mut frame =
        ffmpeg::frame::Audio::new(info.sample_format, sample_count, info.channel_layout());
    for i in 0..frame.planes() {
        frame.data_mut(i).fill(0);
    }
    frame.set_rate(info.sample_rate);
    frame
}

fn create_system_audio_capturer(
    mut tx: mpsc::Sender<AudioFrame>,
    frame_counter: Arc<AtomicU32>,
    drop_counter: Arc<AtomicU32>,
    error_flag: Arc<AtomicBool>,
    last_timestamp: Arc<std::sync::Mutex<Option<Timestamp>>>,
    _target_info: AudioInfo,
    stall_health_tx: output_pipeline::HealthSender,
) -> Result<scap_cpal::Capturer, scap_cpal::CapturerError> {
    let device_info = Direct3DCapture::audio_info();
    let target_info = crate::sources::audio_mixer::AudioMixer::INFO;
    let device_differs_from_target = !device_info.matches_format(&target_info);
    let mut capture_clock =
        crate::sources::capture_clock::CaptureClock::new(cap_timestamp::Timestamps::now());

    let mut resampler = if device_differs_from_target {
        info!(
            device_rate = device_info.sample_rate,
            device_channels = device_info.channels,
            device_format = ?device_info.sample_format,
            target_rate = target_info.sample_rate,
            target_channels = target_info.channels,
            target_format = ?target_info.sample_format,
            "System audio device differs from output target, creating resampler"
        );
        SystemAudioResampler::create(&device_info, &target_info)
    } else {
        None
    };

    scap_cpal::create_capturer(
        {
            let frame_counter = frame_counter.clone();
            let drop_counter = drop_counter.clone();
            let last_timestamp = last_timestamp.clone();
            move |data, info, config| {
                use scap_ffmpeg::*;

                thread_local! {
                    static MMCSS_HANDLE: std::cell::RefCell<
                        Option<cap_mediafoundation_utils::MmcssAudioHandle>,
                    > = const { std::cell::RefCell::new(None) };
                }
                MMCSS_HANDLE.with(|cell| {
                    let mut h = cell.borrow_mut();
                    if h.is_none() {
                        *h = cap_mediafoundation_utils::MmcssAudioHandle::register_audio();
                    }
                });

                let buffer_duration = Duration::from_secs_f64(
                    data.len() as f64
                        / f64::from(config.channels.max(1))
                        / f64::from(config.sample_rate.0.max(1)),
                );
                let timestamp = capture_clock.timestamp(
                    Timestamp::from_cpal(info.timestamp().capture),
                    std::time::Instant::now(),
                    buffer_duration,
                );
                let raw_frame = data.as_ffmpeg(config);

                let frame = if let Some(ref mut ctx) = resampler {
                    match ctx.resample(raw_frame, timestamp) {
                        Some(f) => f,
                        None => {
                            drop_counter.fetch_add(1, atomic::Ordering::Relaxed);
                            return;
                        }
                    }
                } else {
                    AudioFrame::new(raw_frame, timestamp)
                };

                if let Ok(mut guard) = last_timestamp.lock() {
                    *guard = Some(timestamp);
                }

                match output_pipeline::send_with_stall_budget_futures(
                    &mut tx,
                    frame,
                    "screen-system-audio",
                    &stall_health_tx,
                ) {
                    output_pipeline::StallSendOutcome::Sent => {
                        frame_counter.fetch_add(1, atomic::Ordering::Relaxed);
                    }
                    output_pipeline::StallSendOutcome::StalledAndDropped { .. }
                    | output_pipeline::StallSendOutcome::Disconnected => {
                        drop_counter.fetch_add(1, atomic::Ordering::Relaxed);
                    }
                }
            }
        },
        {
            let error_flag = error_flag.clone();
            move |e| {
                warn!("System audio CPAL stream error: {e}");
                error_flag.store(true, atomic::Ordering::Relaxed);
            }
        },
    )
}

impl output_pipeline::AudioSource for SystemAudioSource {
    type Config = SystemAudioSourceConfig;

    fn setup(
        _: Self::Config,
        tx: mpsc::Sender<AudioFrame>,
        ctx: &mut SetupCtx,
    ) -> impl Future<Output = anyhow::Result<Self>> + 'static
    where
        Self: Sized,
    {
        let cancel_token = ctx.stop_token().child_token();

        ctx.tasks().spawn("system-audio", {
            let cancel = cancel_token.clone();
            async move {
                cancel.cancelled().await;
                Ok(())
            }
        });

        let audio_info = crate::sources::audio_mixer::AudioMixer::INFO;
        let device_name = get_current_device_name();

        let frame_counter: Arc<AtomicU32> = Arc::new(AtomicU32::new(0));
        let drop_counter: Arc<AtomicU32> = Arc::new(AtomicU32::new(0));
        let error_flag = Arc::new(AtomicBool::new(false));
        let last_timestamp: Arc<std::sync::Mutex<Option<Timestamp>>> =
            Arc::new(std::sync::Mutex::new(None));
        let device_switch_count: Arc<AtomicU32> = Arc::new(AtomicU32::new(0));
        let silence_frame_count: Arc<AtomicU32> = Arc::new(AtomicU32::new(0));

        let stall_health_tx_for_setup = ctx.health_tx().clone();
        let setup_result = create_system_audio_capturer(
            tx.clone(),
            frame_counter.clone(),
            drop_counter.clone(),
            error_flag.clone(),
            last_timestamp.clone(),
            audio_info,
            stall_health_tx_for_setup,
        );

        let state = Arc::new(std::sync::Mutex::new(CapturerState {
            capturer: None,
            is_started: false,
            device_name,
        }));

        let stall_health_tx_for_watcher = ctx.health_tx().clone();
        let runtime = tokio::runtime::Handle::current();
        ctx.tasks().spawn_thread("system-audio-watcher", {
            let state = state.clone();
            let mut watcher_tx = tx.clone();
            let frame_counter = frame_counter.clone();
            let drop_counter = drop_counter.clone();
            let error_flag = error_flag.clone();
            let last_timestamp = last_timestamp.clone();
            let cancel = cancel_token.clone();
            let device_switch_count = device_switch_count.clone();
            let silence_frame_count = silence_frame_count.clone();
            let stall_health_tx = stall_health_tx_for_watcher;

            move || {
                let silence_chunk_samples = (audio_info.sample_rate as f64
                    * SILENCE_CHUNK_DURATION.as_secs_f64())
                .ceil() as usize;

                loop {
                    if runtime
                        .block_on(async {
                            tokio::time::timeout(DEVICE_POLL_INTERVAL, cancel.cancelled()).await
                        })
                        .is_ok()
                    {
                        break;
                    }

                    let current_name = get_current_device_name();
                    let mut guard = match state.lock() {
                        Ok(g) => g,
                        Err(_) => break,
                    };

                    let stream_error = error_flag.swap(false, atomic::Ordering::Relaxed);
                    let device_changed = current_name != guard.device_name;
                    let needs_retry = guard.capturer.is_none() && guard.is_started;

                    if !device_changed && !stream_error && !needs_retry {
                        continue;
                    }

                    if device_changed {
                        info!(
                            old_device = guard.device_name,
                            new_device = current_name,
                            "Default audio output device changed"
                        );
                        device_switch_count.fetch_add(1, atomic::Ordering::Relaxed);
                    } else if stream_error {
                        info!("System audio stream error detected, recreating capturer");
                    } else {
                        info!("Retrying system audio capturer creation");
                    }

                    let was_started = guard.is_started;

                    if let Some(old_capturer) = guard.capturer.take() {
                        if was_started {
                            let _ = old_capturer.pause();
                        }
                        drop(old_capturer);
                    }

                    let base_ts = last_timestamp.lock().ok().and_then(|g| *g);
                    if let Some(mut ts) = base_ts {
                        let chunk_duration = Duration::from_secs_f64(
                            silence_chunk_samples as f64 / audio_info.sample_rate as f64,
                        );
                        for _ in 0..SILENCE_CHUNKS_ON_SWITCH {
                            ts = ts + chunk_duration;
                            let silence = create_silence_frame(&audio_info, silence_chunk_samples);
                            let frame = AudioFrame::new(silence, ts);
                            match output_pipeline::send_with_stall_budget_futures(
                                &mut watcher_tx,
                                frame,
                                "screen-system-audio:silence-fill",
                                &stall_health_tx,
                            ) {
                                output_pipeline::StallSendOutcome::Sent => {
                                    silence_frame_count.fetch_add(1, atomic::Ordering::Relaxed);
                                }
                                output_pipeline::StallSendOutcome::StalledAndDropped { .. } => {
                                    drop_counter.fetch_add(1, atomic::Ordering::Relaxed);
                                    break;
                                }
                                output_pipeline::StallSendOutcome::Disconnected => break,
                            }
                        }
                        if let Ok(mut lt) = last_timestamp.lock() {
                            *lt = Some(ts);
                        }
                    }

                    match create_system_audio_capturer(
                        watcher_tx.clone(),
                        frame_counter.clone(),
                        drop_counter.clone(),
                        error_flag.clone(),
                        last_timestamp.clone(),
                        audio_info,
                        stall_health_tx.clone(),
                    ) {
                        Ok(new_capturer) => {
                            if was_started {
                                match new_capturer.play() {
                                    Ok(()) => {
                                        info!(
                                            device = current_name,
                                            "System audio capturer restarted on new device"
                                        );
                                    }
                                    Err(e) => {
                                        warn!(
                                            device = current_name,
                                            error = %e,
                                            "Failed to start capturer on new device, will retry"
                                        );
                                        guard.device_name = current_name;
                                        continue;
                                    }
                                }
                            }
                            guard.capturer = Some(new_capturer);
                            guard.device_name = current_name;
                        }
                        Err(e) => {
                            warn!(
                                device = current_name,
                                error = %e,
                                "Failed to create capturer for new audio device, will retry"
                            );
                            guard.device_name = current_name;
                        }
                    }
                }

                Ok(())
            }
        });

        let cancel = cancel_token.clone();

        async move {
            let capturer = setup_result.map_err(|e| anyhow!("{e}"))?;
            if capturer.has_silence_keepalive() {
                info!("System audio loopback silence keepalive active");
            } else {
                warn!(
                    "System audio loopback has no silence keepalive; \
                     capture will only produce packets while other apps play audio"
                );
            }
            if let Ok(mut guard) = state.lock() {
                guard.capturer = Some(capturer);
            }

            tokio::spawn({
                let cancel = cancel.clone();
                async move {
                    loop {
                        tokio::select! {
                            _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                            _ = cancel.cancelled() => break,
                        }
                        let captured = frame_counter.load(atomic::Ordering::Relaxed);
                        let dropped = drop_counter.load(atomic::Ordering::Relaxed);
                        let switches = device_switch_count.load(atomic::Ordering::Relaxed);
                        let silence = silence_frame_count.load(atomic::Ordering::Relaxed);
                        let total = captured + dropped;

                        if dropped > 0 || switches > 0 {
                            let drop_pct = if total > 0 {
                                100.0 * dropped as f64 / total as f64
                            } else {
                                0.0
                            };
                            warn!(
                                captured = captured,
                                dropped = dropped,
                                drop_pct = format!("{:.1}%", drop_pct),
                                device_switches = switches,
                                silence_frames = silence,
                                "System audio capture stats"
                            );
                        } else if captured > 0 {
                            debug!(captured = captured, "System audio frames captured");
                        }
                    }
                }
            });

            Ok(Self {
                state,
                cancel_token: cancel,
                audio_info,
            })
        }
    }

    fn audio_info(&self) -> cap_media_info::AudioInfo {
        self.audio_info
    }

    fn start(&mut self) -> impl Future<Output = anyhow::Result<()>> {
        let result = match self.state.lock() {
            Ok(mut guard) => {
                guard.is_started = true;
                match &guard.capturer {
                    Some(c) => c.play().map_err(|e| anyhow!("{e}")),
                    None => Ok(()),
                }
            }
            Err(_) => Err(anyhow!("System audio state lock poisoned")),
        };
        async move { result }
    }

    fn stop(&mut self) -> impl Future<Output = anyhow::Result<()>> {
        self.cancel_token.cancel();
        if let Ok(guard) = self.state.lock()
            && let Some(ref capturer) = guard.capturer
            && let Err(err) = capturer.pause()
        {
            warn!("system audio capturer pause failed: {err}");
        }
        async { Ok(()) }
    }
}

#[cfg(test)]
mod first_screen_frame_tests {
    use super::*;

    fn signal() -> (FirstScreenFrame, oneshot::Receiver<Result<(), String>>) {
        let (sender, receiver) = oneshot::channel();
        (
            FirstScreenFrame(Arc::new(Mutex::new(Some(sender)))),
            receiver,
        )
    }

    #[tokio::test]
    async fn accepted_frame_acknowledges_startup_once() {
        let (signal, receiver) = signal();
        signal.complete(Ok(()));
        signal.complete(Err("later close".into()));
        wait_for_first_screen_frame(receiver, Duration::from_millis(20))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn early_closed_source_cannot_become_ready_on_a_late_frame() {
        let (signal, receiver) = signal();
        signal.complete(Err("capture target lost".into()));
        signal.complete(Ok(()));
        let error = wait_for_first_screen_frame(receiver, Duration::from_millis(20))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("capture target lost"));
    }

    #[tokio::test]
    async fn no_accepted_screen_frame_is_a_startup_error() {
        let (_signal, receiver) = signal();
        let error = wait_for_first_screen_frame(receiver, Duration::from_millis(1))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("no accepted frame"));
    }

    #[tokio::test]
    async fn dropped_capture_thread_is_not_startup_success() {
        let (signal, receiver) = signal();
        drop(signal);
        let error = wait_for_first_screen_frame(receiver, Duration::from_millis(20))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("closed before its first frame"));
    }
}

#[cfg(test)]
mod gpu_frame_scaler_tests {
    use super::*;

    const RED: [u8; 4] = [255, 0, 0, 255];
    const BLUE: [u8; 4] = [0, 0, 255, 255];
    const GREEN: [u8; 4] = [0, 255, 0, 255];

    #[test]
    fn letterbox_keeps_proportions_and_centres() {
        assert_eq!(letterbox_rect((300, 200), (200, 200)), (0, 33, 200, 133));
        assert_eq!(
            letterbox_rect((1080, 1920), (1920, 1080)),
            (656, 0, 608, 1080)
        );
        assert_eq!(
            letterbox_rect((1920, 1080), (1920, 1080)),
            (0, 0, 1920, 1080)
        );
        assert_eq!(letterbox_rect((0, 0), (640, 480)), (80, 0, 480, 480));
        let (x, y, width, height) = letterbox_rect((3840, 10), (1280, 720));
        assert!(width == 1280 && height >= 1 && x == 0 && y + height <= 720);
    }

    fn texture(
        device: &ID3D11Device,
        width: u32,
        height: u32,
        pixel: impl Fn(u32) -> [u8; 4],
    ) -> ID3D11Texture2D {
        let pixels: Vec<u8> = (0..height)
            .flat_map(|_| (0..width).flat_map(&pixel))
            .collect();
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let data = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(),
            SysMemPitch: width * 4,
            SysMemSlicePitch: 0,
        };
        let mut texture = None;
        unsafe { device.CreateTexture2D(&desc, Some(&data), Some(&mut texture)) }.unwrap();
        texture.unwrap()
    }

    fn pixel(frame: &ffmpeg::frame::Video, x: usize, y: usize) -> [u8; 4] {
        let start = y * frame.stride(0) + x * 4;
        frame.data(0)[start..start + 4].try_into().unwrap()
    }

    fn near(actual: [u8; 4], expected: [u8; 4]) -> bool {
        actual[..3]
            .iter()
            .zip(&expected[..3])
            .all(|(a, e)| a.abs_diff(*e) <= 16)
    }

    #[test]
    fn a_resized_window_is_letterboxed_on_the_gpu_into_independent_frames() {
        let Ok(device) = crate::capture_pipeline::create_d3d_device() else {
            eprintln!("no Direct3D device; skipping");
            return;
        };
        let context = unsafe { device.GetImmediateContext() }.unwrap();
        let scaler = match GpuFrameScaler::new(
            &device,
            &context,
            scap_direct3d::PixelFormat::R8G8B8A8Unorm,
            (300, 200),
            (200, 200),
        ) {
            Ok(scaler) => scaler,
            Err(error) => {
                eprintln!("no GPU video processor ({error}); skipping");
                return;
            }
        };
        assert!(scaler.fits(&device, 300, 200));
        assert!(!scaler.fits(&device, 302, 200));

        let halves = texture(&device, 300, 200, |x| if x < 150 { RED } else { BLUE });
        let first = scaler.scale(&halves).unwrap();
        let green = texture(&device, 300, 200, |_| GREEN);
        let second = scaler.scale(&green).unwrap();

        let read = |texture: &ID3D11Texture2D| {
            let mut frame = ffmpeg::frame::Video::new(ffmpeg::format::Pixel::RGBA, 200, 200);
            scaler
                .readback
                .read(
                    texture,
                    200,
                    200,
                    scap_direct3d::PixelFormat::R8G8B8A8Unorm,
                    &mut frame,
                )
                .unwrap();
            frame
        };
        let first = read(&first);
        for (x, y) in [(100, 5), (100, 28), (100, 172), (100, 195)] {
            assert!(near(pixel(&first, x, y), [0, 0, 0, 255]), "bar at {x},{y}");
        }
        assert!(near(pixel(&first, 40, 100), RED));
        assert!(near(pixel(&first, 160, 100), BLUE));
        let second = read(&second);
        assert!(near(pixel(&second, 40, 100), GREEN));
        assert!(near(pixel(&second, 100, 5), [0, 0, 0, 255]));
    }
}

#[cfg(test)]
mod capture_target_tests {
    use super::*;
    use scap_targets::bounds::{PhysicalPosition, PhysicalSize};

    fn bounds() -> CropBounds {
        CropBounds::new(
            PhysicalPosition::new(120.0, 80.0),
            PhysicalSize::new(640.0, 480.0),
        )
    }

    #[test]
    fn a_display_target_keeps_its_crop() {
        let kept = crop_for_target(None, Some(bounds())).expect("crop kept");
        assert_eq!(kept.position().x(), 120.0);
        assert_eq!(kept.size().width(), 640.0);
        assert!(crop_for_target(None, None).is_none());
    }

    #[test]
    fn a_window_recording_is_sized_to_its_capture_item_floored_to_even() {
        let size = even_capture_size(801, 601).expect("size");
        assert_eq!((size.width(), size.height()), (800.0, 600.0));
        let size = even_capture_size(786, 593).expect("size");
        assert_eq!((size.width(), size.height()), (786.0, 592.0));
        assert!(even_capture_size(1, 600).is_none());
        assert!(even_capture_size(-4, 600).is_none());
    }

    #[test]
    fn a_window_target_captures_the_window_rather_than_a_crop_of_the_display() {
        let window: WindowId = "1234".parse().unwrap();
        assert!(crop_for_target(Some(&window), Some(bounds())).is_none());
    }
}
