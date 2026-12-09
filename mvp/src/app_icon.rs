use std::sync::OnceLock;

#[path = "app_icon_render.rs"]
mod render;

pub use render::{APP_ICON_SIZES, encode_ico, encode_ico_dib, render_rgba};

pub fn favicon_ico_bytes() -> &'static [u8] {
    static FAVICON: OnceLock<Vec<u8>> = OnceLock::new();
    FAVICON.get_or_init(|| encode_ico(&[16, 32, 48]))
}

#[cfg(windows)]
pub use native::{OwnedIcon, create_tray_icon, tao_icon};

#[cfg(windows)]
mod native {
    use super::{encode_ico_dib, render_rgba};
    use anyhow::Result;
    use tao::window::Icon;
    use windows::Win32::UI::{
        HiDpi::{GetDpiForSystem, GetSystemMetricsForDpi},
        WindowsAndMessaging::{
            CreateIconFromResourceEx, DestroyIcon, GetSystemMetrics, HICON, LR_DEFAULTCOLOR,
            SM_CXSMICON,
        },
    };

    pub fn tao_icon(size: u32) -> Result<Icon> {
        Ok(Icon::from_rgba(render_rgba(size), size, size)?)
    }

    pub struct OwnedIcon(HICON);

    impl OwnedIcon {
        pub fn raw(&self) -> HICON {
            self.0
        }
    }

    impl Drop for OwnedIcon {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = DestroyIcon(self.0);
                }
            }
        }
    }

    pub fn create_tray_icon() -> Result<OwnedIcon> {
        let mut size = unsafe { GetSystemMetricsForDpi(SM_CXSMICON, GetDpiForSystem()) };
        if size <= 0 {
            size = unsafe { GetSystemMetrics(SM_CXSMICON) };
        }
        let size = size.clamp(16, 64);
        let dib = encode_ico_dib(size as u32);
        let icon = unsafe {
            CreateIconFromResourceEx(&dib, true, 0x0003_0000, size, size, LR_DEFAULTCOLOR)
        }?;
        Ok(OwnedIcon(icon))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_size_has_transparent_corners_and_a_white_mark_on_blue() {
        for &size in APP_ICON_SIZES {
            let rgba = render_rgba(size);
            let n = size as usize;
            assert_eq!(rgba.len(), n * n * 4);
            for corner in [0, n - 1, n * (n - 1), n * n - 1] {
                assert_eq!(rgba[4 * corner + 3], 0, "{size}px corner");
            }
            let pixels = rgba.chunks_exact(4);
            assert!(pixels.clone().any(|p| p[2] > p[0] && p[3] == 255));
            assert!(
                pixels
                    .clone()
                    .any(|p| p[..3].iter().all(|v| *v > 240) && p[3] == 255),
                "{size}px mark"
            );
            assert!(pixels.into_iter().any(|p| (1..255).contains(&p[3])));
        }
    }

    fn dword(bytes: &[u8], offset: usize) -> usize {
        u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize
    }

    #[test]
    fn ico_directory_points_to_each_complete_dib() {
        let ico = encode_ico(APP_ICON_SIZES);
        assert_eq!(&ico[..6], &[0, 0, 1, 0, 7, 0]);
        let mut offset = 6 + 16 * APP_ICON_SIZES.len();
        for (&size, entry) in APP_ICON_SIZES.iter().zip(ico[6..].chunks_exact(16)) {
            let n = size as usize;
            let len = 40 + n * (4 * n + 4 * n.div_ceil(32));
            let dim = if size == 256 { 0 } else { size as u8 };
            assert_eq!(&entry[..8], &[dim, dim, 0, 0, 1, 0, 32, 0]);
            assert_eq!(dword(entry, 8), len);
            assert_eq!(dword(entry, 12), offset);
            let dib = &ico[offset..offset + len];
            assert_eq!(dword(dib, 0), 40);
            assert_eq!(dword(dib, 4), n);
            assert_eq!(dword(dib, 8), 2 * n);
            assert_eq!(&dib[12..20], &[1, 0, 32, 0, 0, 0, 0, 0]);
            assert!([0, len - 40].contains(&dword(dib, 20)));
            offset += len;
        }
        assert_eq!(offset, ico.len());
    }

    #[test]
    fn dib_preserves_bottom_up_bgra_and_masks_only_transparent_pixels() {
        let n = 20usize;
        let rgba = render_rgba(n as u32);
        let dib = encode_ico_dib(n as u32);
        let mask = &dib[40 + rgba.len()..];
        for (i, p) in rgba.chunks_exact(4).enumerate() {
            let x = i % n;
            let row = n - 1 - i / n;
            let offset = 40 + (row * n + x) * 4;
            assert_eq!(&dib[offset..offset + 4], &[p[2], p[1], p[0], p[3]]);
            assert_eq!(mask[row * 4 + x / 8] & (0x80 >> (x % 8)) != 0, p[3] == 0);
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_loads_window_taskbar_and_tray_icons() -> anyhow::Result<()> {
        use windows::Win32::{
            Graphics::Gdi::DeleteObject,
            UI::WindowsAndMessaging::{GetIconInfo, ICONINFO},
        };

        tao_icon(32)?;
        tao_icon(64)?;
        let icon = create_tray_icon()?;
        let mut info = ICONINFO::default();
        unsafe { GetIconInfo(icon.raw(), &mut info) }?;
        // GetIconInfo transfers ownership of both bitmaps to its caller.
        let released = [info.hbmColor, info.hbmMask]
            .map(|bitmap| !bitmap.is_invalid() && unsafe { DeleteObject(bitmap.into()) }.as_bool());
        assert_eq!(released, [true, true]);
        drop(icon);
        Ok(())
    }
}
