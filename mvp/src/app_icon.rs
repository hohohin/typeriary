use std::sync::OnceLock;

#[path = "app_icon_render.rs"]
mod render;

pub use render::{
    APP_ICON_SIZES, CLASSIC_BLUE_ICON_PALETTE, DEFAULT_ICON_PALETTE, IconPalette, encode_ico,
    encode_ico_dib, encode_ico_dib_with_palette, encode_ico_with_palette, render_rgba,
    render_rgba_with_palette,
};

pub fn favicon_ico_bytes() -> &'static [u8] {
    static FAVICON: OnceLock<Vec<u8>> = OnceLock::new();
    FAVICON.get_or_init(|| encode_ico(&[16, 32, 48]))
}

pub fn favicon_ico_bytes_for(palette: IconPalette) -> Vec<u8> {
    encode_ico_with_palette(&[16, 32, 48], palette)
}

#[cfg(windows)]
pub use native::{OwnedIcon, create_tray_icon, create_tray_icon_for, tao_icon, tao_icon_for};

#[cfg(windows)]
mod native {
    use super::{
        DEFAULT_ICON_PALETTE, IconPalette, encode_ico_dib_with_palette, render_rgba_with_palette,
    };
    use anyhow::Result;
    use tao::window::Icon;
    use windows::{
        Win32::UI::{
            HiDpi::{GetDpiForSystem, GetDpiForWindow, GetSystemMetricsForDpi},
            WindowsAndMessaging::{
                CreateIconFromResourceEx, DestroyIcon, FindWindowW, GetSystemMetrics, HICON,
                LR_DEFAULTCOLOR, SM_CXSMICON,
            },
        },
        core::{PCWSTR, w},
    };

    pub fn tao_icon(size: u32) -> Result<Icon> {
        tao_icon_for(size, DEFAULT_ICON_PALETTE)
    }

    pub fn tao_icon_for(size: u32, palette: IconPalette) -> Result<Icon> {
        Ok(Icon::from_rgba(
            render_rgba_with_palette(size, palette),
            size,
            size,
        )?)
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
        create_tray_icon_for(DEFAULT_ICON_PALETTE)
    }

    fn live_taskbar_dpi() -> u32 {
        unsafe {
            let taskbar_dpi = FindWindowW(w!("Shell_TrayWnd"), PCWSTR::null())
                .ok()
                .map(|hwnd| GetDpiForWindow(hwnd))
                .unwrap_or(0);
            if taskbar_dpi > 0 {
                return taskbar_dpi;
            }
            let system_dpi = GetDpiForSystem();
            if system_dpi > 0 { system_dpi } else { 96 }
        }
    }

    pub fn create_tray_icon_for(palette: IconPalette) -> Result<OwnedIcon> {
        let dpi = live_taskbar_dpi();
        let mut size = unsafe { GetSystemMetricsForDpi(SM_CXSMICON, dpi) };
        if size <= 0 {
            size = unsafe { GetSystemMetrics(SM_CXSMICON) };
        }
        let size = size.clamp(16, 64);
        let dib = encode_ico_dib_with_palette(size as u32, palette);
        let icon = unsafe {
            CreateIconFromResourceEx(&dib, true, 0x0003_0000, size, size, LR_DEFAULTCOLOR)
        }?;
        Ok(OwnedIcon(icon))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ASTER_ICON_PALETTE: IconPalette = IconPalette {
        top: [122.0, 104.0, 240.0],
        middle: [98.0, 80.0, 224.0],
        bottom: [74.0, 58.0, 186.0],
        mark: [255.0, 255.0, 255.0],
        rim: [212.0, 245.0, 66.0],
    };

    #[test]
    fn each_size_has_transparent_corners_and_theme_palettes_render_distinct_marks() {
        for &size in APP_ICON_SIZES {
            let firefly = render_rgba(size);
            let n = size as usize;
            assert_eq!(firefly.len(), n * n * 4);
            for corner in [0, n - 1, n * (n - 1), n * n - 1] {
                assert_eq!(firefly[4 * corner + 3], 0, "{size}px corner");
            }
            let pixels = firefly.chunks_exact(4);
            // Firefly Cockpit renders a dark obsidian plate with a fluorescent lime mark.
            assert!(
                pixels
                    .clone()
                    .any(|p| p[0] < 45 && p[1] < 45 && p[2] < 70 && p[3] == 255),
                "{size}px obsidian plate"
            );
            assert!(
                pixels
                    .clone()
                    .any(|p| p[0] > 200 && p[1] > 235 && p[2] < 80 && p[3] == 255),
                "{size}px lime mark"
            );
            assert!(pixels.into_iter().any(|p| (1..255).contains(&p[3])));

            let aster = render_rgba_with_palette(size, ASTER_ICON_PALETTE);
            assert!(
                aster
                    .chunks_exact(4)
                    .any(|p| p[2] > 180 && p[0] > 70 && p[3] == 255),
                "{size}px aster lavender plate"
            );
            assert!(
                aster
                    .chunks_exact(4)
                    .any(|p| p[..3].iter().all(|v| *v > 240) && p[3] == 255),
                "{size}px aster white mark"
            );

            let classic = render_rgba_with_palette(size, CLASSIC_BLUE_ICON_PALETTE);
            assert!(
                classic
                    .chunks_exact(4)
                    .any(|p| p[2] > p[0] && p[3] == 255),
                "{size}px classic blue plate"
            );
            assert!(
                classic
                    .chunks_exact(4)
                    .any(|p| p[..3].iter().all(|v| *v > 240) && p[3] == 255),
                "{size}px classic white mark"
            );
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
        tao_icon_for(64, ASTER_ICON_PALETTE)?;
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
