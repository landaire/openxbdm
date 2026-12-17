#[diplomat::bridge]
pub mod ffi {
    use openxbdm_client::commands::ColorSpace;
    use openxbdm_client::commands::Screenshot;

    use crate::buffers::ffi::OpenxbdmBytes;

    /// `screenshot` reply: the raw framebuffer plus its metadata.
    #[diplomat::opaque]
    pub struct OpenxbdmScreenshot(Screenshot);

    impl From<Screenshot> for OpenxbdmScreenshot {
        fn from(screenshot: Screenshot) -> Self {
            Self(screenshot)
        }
    }

    impl OpenxbdmScreenshot {
        pub fn pitch(&self) -> u32 {
            self.0.metadata.pitch
        }

        pub fn width(&self) -> u32 {
            self.0.metadata.width
        }

        pub fn height(&self) -> u32 {
            self.0.metadata.height
        }

        /// `D3DFORMAT` value of the surface with the `0x80000000` the
        /// monitor sets stripped.
        pub fn format_raw(&self) -> u32 {
            self.0.metadata.format.raw()
        }

        /// True when the format and color space have a decoder, so
        /// `to_rgba8` succeeds unless the body is short.
        pub fn is_decodable(&self) -> bool {
            let metadata = &self.0.metadata;
            metadata.format.layout().is_some()
                && !matches!(metadata.colorspace, ColorSpace::Unknown(_))
        }

        pub fn offset_x(&self) -> u32 {
            self.0.metadata.offset_x
        }

        pub fn offset_y(&self) -> u32 {
            self.0.metadata.offset_y
        }

        pub fn framebuffer_size(&self) -> u32 {
            self.0.metadata.framebuffer_size
        }

        pub fn shown_width(&self) -> u32 {
            self.0.metadata.shown_width
        }

        pub fn shown_height(&self) -> u32 {
            self.0.metadata.shown_height
        }

        /// `D3DCOLORSPACE` value of the surface.
        pub fn colorspace(&self) -> u32 {
            self.0.metadata.colorspace.raw()
        }

        pub fn data_len(&self) -> usize {
            self.0.data.len()
        }

        pub fn copy_data(&self, dst: &mut [u8]) -> usize {
            let len = self.0.data.len().min(dst.len());
            dst[..len].copy_from_slice(&self.0.data[..len]);

            len
        }

        /// Decode the raw framebuffer into a `width * height * 4` RGBA
        /// byte buffer. Returns a zero-length handle when the format or
        /// color space has no decoder or the body is short.
        pub fn to_rgba8(&self) -> Box<OpenxbdmBytes> {
            Box::new(OpenxbdmBytes(self.0.to_rgba8().unwrap_or_default()))
        }
    }
}
