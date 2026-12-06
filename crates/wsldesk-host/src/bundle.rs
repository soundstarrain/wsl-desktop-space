use std::sync::OnceLock;

use sha2::{Digest, Sha256};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EmbeddedAsset {
    pub path: &'static str,
    pub contents: &'static str,
}

// Paths are relative to the deployment directory, in bytewise ascending order.
pub const ASSETS: &[EmbeddedAsset] = &[
    EmbeddedAsset {
        path: "clipboard_bridge.py",
        contents: include_str!("../../../linux/clipboard_bridge.py"),
    },
    EmbeddedAsset {
        path: "clipboard_image.py",
        contents: include_str!("../../../linux/clipboard_image.py"),
    },
    EmbeddedAsset {
        path: "clipboard_stdio.py",
        contents: include_str!("../../../linux/clipboard_stdio.py"),
    },
    EmbeddedAsset {
        path: "clipboard_wayland.py",
        contents: include_str!("../../../linux/clipboard_wayland.py"),
    },
    EmbeddedAsset {
        path: "clipboard_x11.py",
        contents: include_str!("../../../linux/clipboard_x11.py"),
    },
    EmbeddedAsset {
        path: "ns_exec.py",
        contents: include_str!("../../../linux/ns_exec.py"),
    },
    EmbeddedAsset {
        path: "plasma_input.py",
        contents: include_str!("../../../linux/plasma_input.py"),
    },
    EmbeddedAsset {
        path: "profiles/__init__.py",
        contents: include_str!("../../../linux/profiles/__init__.py"),
    },
    EmbeddedAsset {
        path: "profiles/labwc_wayland.py",
        contents: include_str!("../../../linux/profiles/labwc_wayland.py"),
    },
    EmbeddedAsset {
        path: "profiles/plasma_wayland.py",
        contents: include_str!("../../../linux/profiles/plasma_wayland.py"),
    },
    EmbeddedAsset {
        path: "profiles/sway_wayland.py",
        contents: include_str!("../../../linux/profiles/sway_wayland.py"),
    },
    EmbeddedAsset {
        path: "profiles/xwayland_xfce.py",
        contents: include_str!("../../../linux/profiles/xwayland_xfce.py"),
    },
    EmbeddedAsset {
        path: "session_gate.py",
        contents: include_str!("../../../linux/session_gate.py"),
    },
    EmbeddedAsset {
        path: "setup/setup_plasma_ubuntu.sh",
        contents: include_str!("../../../linux/setup/setup_plasma_ubuntu.sh"),
    },
    EmbeddedAsset {
        path: "wsldesk_agent.py",
        contents: include_str!("../../../linux/wsldesk_agent.py"),
    },
    EmbeddedAsset {
        path: "x11_window.py",
        contents: include_str!("../../../linux/x11_window.py"),
    },
    EmbeddedAsset {
        path: "xkb/rules/evdev",
        contents: include_str!("../../../linux/xkb/rules/evdev"),
    },
    EmbeddedAsset {
        path: "xkb/symbols/wsldesk",
        contents: include_str!("../../../linux/xkb/symbols/wsldesk"),
    },
];

pub fn bundle_sha256() -> &'static str {
    static DIGEST: OnceLock<String> = OnceLock::new();
    DIGEST.get_or_init(|| {
        let mut hasher = Sha256::new();
        for asset in ASSETS {
            // Length-prefix both fields so different path/content splits cannot collide.
            for bytes in [asset.path.as_bytes(), asset.contents.as_bytes()] {
                hasher.update((bytes.len() as u64).to_be_bytes());
                hasher.update(bytes);
            }
        }
        format!("{:x}", hasher.finalize())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_assets_are_sorted_unique_and_lf_only() {
        assert!(ASSETS.windows(2).all(|pair| pair[0].path < pair[1].path));
        for asset in ASSETS {
            assert!(!asset.contents.contains('\r'), "{}", asset.path);
            assert!(!asset.contents.contains('\0'), "{}", asset.path);
            assert!(!asset.contents.starts_with('\u{feff}'), "{}", asset.path);
            assert!(asset.contents.ends_with('\n'), "{}", asset.path);
        }
        let digest = bundle_sha256();
        assert_eq!(digest.len(), 64);
        assert!(digest.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_eq!(digest, bundle_sha256());
    }
}
