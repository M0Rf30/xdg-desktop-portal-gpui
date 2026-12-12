//! The sidebar's Devices: the filesystems that are mounted now, from `/proc/self/mountinfo`.
//!
//! Three kinds are of interest to someone choosing a file: removable media and other disks
//! mounted where the desktop and the administrator put them (`/run/media/<user>`, `/media`,
//! `/mnt`), mounts of the user's own under the home folder, and network or FUSE mounts, among
//! them the locations GVfs mounts under `$XDG_RUNTIME_DIR/gvfs`. Pseudo filesystems, the
//! document portal's FUSE mount and the like are not. No GIO is involved: a mount made by
//! `mount`, `udisksctl`, `sshfs` or a file manager looks the same here.

use std::path::{Path, PathBuf};

use percent_encoding::percent_decode_str;

/// One line of `mountinfo`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mount {
    pub point: PathBuf,
    pub fstype: String,
    /// The device, or what was mounted (`server:/export`).
    pub source: String,
}

/// A mounted place the sidebar lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Volume {
    pub path: PathBuf,
    pub name: String,
    /// Across the network, or a FUSE file system: not a disk.
    pub network: bool,
}

/// Who the mounts are for.
pub struct Owner<'a> {
    pub user: &'a str,
    pub home: &'a Path,
    pub runtime_dir: Option<&'a Path>,
}

/// File systems that are the kernel's or a service's, never somewhere to keep documents.
const PSEUDO: &[&str] = &[
    "proc",
    "sysfs",
    "cgroup",
    "cgroup2",
    "devpts",
    "devtmpfs",
    "securityfs",
    "debugfs",
    "tracefs",
    "bpf",
    "configfs",
    "fusectl",
    "mqueue",
    "hugetlbfs",
    "pstore",
    "autofs",
    "binfmt_misc",
    "rpc_pipefs",
    "nsfs",
    "efivarfs",
    "selinuxfs",
    "overlay",
    "fuse.portal",
    "fuse.gvfsd-fuse",
];

/// File systems that live on another machine.
const NETWORK: &[&str] = &[
    "nfs",
    "nfs4",
    "cifs",
    "smb3",
    "smbfs",
    "9p",
    "ceph",
    "glusterfs",
    "davfs",
    "afs",
    "lustre",
    "ncpfs",
];

/// The mounts in the text of `mountinfo`: `id parent dev root point options [tags] - type source …`.
/// Mounts whose path is not valid UTF-8 are left out.
pub fn parse_mountinfo(text: &str) -> Vec<Mount> {
    text.lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split(' ').collect();
            let dash = fields.iter().position(|f| *f == "-")?;
            Some(Mount {
                point: PathBuf::from(unescape(fields.get(4)?)?),
                fstype: (*fields.get(dash + 1)?).to_owned(),
                source: unescape(fields.get(dash + 2)?).unwrap_or_default(),
            })
        })
        .collect()
}

/// `\040` and the like in a mountinfo path: octal escapes for the bytes that would split a
/// field.
fn unescape(field: &str) -> Option<String> {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let octal = (bytes[i] == b'\\')
            .then(|| bytes.get(i + 1..i + 4))
            .flatten()
            .filter(|d| d.iter().all(|b| (b'0'..=b'7').contains(b)))
            .map(|d| d.iter().fold(0u32, |n, b| n * 8 + u32::from(b - b'0')));
        match octal {
            Some(byte) => {
                out.push(byte as u8);
                i += 4;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

/// The mounts worth listing, removable and local disks first. `gvfs` lists the folders that
/// are mounted inside the GVfs FUSE folder, and `share` names a network share from its
/// `(share, server)`.
pub fn volumes(
    mounts: &[Mount],
    owner: &Owner,
    gvfs: impl Fn(&Path) -> Vec<PathBuf>,
    share: impl Fn(&str, &str) -> String,
) -> Vec<Volume> {
    let gvfs_dir = owner.runtime_dir.map(|dir| dir.join("gvfs"));
    let mut found: Vec<Volume> = Vec::new();
    for mount in mounts {
        let volume = if gvfs_dir.as_deref() == Some(mount.point.as_path()) {
            for path in gvfs(&mount.point) {
                let name = gvfs_name(&path, &share);
                push(
                    &mut found,
                    Volume {
                        path,
                        name,
                        network: true,
                    },
                );
            }
            continue;
        } else {
            classify(mount, owner)
        };
        if let Some(volume) = volume {
            push(&mut found, volume);
        }
    }
    found.sort_by(|a, b| a.network.cmp(&b.network).then_with(|| a.path.cmp(&b.path)));
    found
}

/// Adds `volume`, replacing one at the same place: of mounts stacked on a folder, the last
/// is what is seen.
fn push(found: &mut Vec<Volume>, volume: Volume) {
    found.retain(|v| v.path != volume.path);
    found.push(volume);
}

fn classify(mount: &Mount, owner: &Owner) -> Option<Volume> {
    if PSEUDO.contains(&mount.fstype.as_str()) || mount.point == Path::new("/") {
        return None;
    }
    let point = mount.point.as_path();
    let network = NETWORK.contains(&mount.fstype.as_str()) || mount.fstype.starts_with("fuse.");
    let removable_roots = [
        Path::new("/run/media").join(owner.user),
        Path::new("/media").join(owner.user),
        PathBuf::from("/media"),
        PathBuf::from("/mnt"),
    ];
    let in_roots = point
        .parent()
        .is_some_and(|parent| removable_roots.iter().any(|root| root == parent));
    let under_home = point.strip_prefix(owner.home).is_ok_and(|rest| {
        !rest.as_os_str().is_empty()
            && rest
                .components()
                .all(|c| !c.as_os_str().to_string_lossy().starts_with('.'))
    });
    let user_mount = under_home && (network || mount.source.starts_with("/dev/"));
    // A FUSE mount of a program (an AppImage, a snap) is not a place to go to; one of the
    // user's own is.
    let fuse_ok = !mount.fstype.starts_with("fuse.") || in_roots || under_home;
    let listed = if NETWORK.contains(&mount.fstype.as_str()) {
        true
    } else {
        (in_roots || user_mount) && fuse_ok
    };
    listed.then(|| Volume {
        path: mount.point.clone(),
        name: point
            .file_name()
            .unwrap_or(point.as_os_str())
            .to_string_lossy()
            .into_owned(),
        network,
    })
}

/// The name of a location GVfs mounted, from the folder's name: `smb-share:server=nas,share=docs`
/// is the share `docs` on `nas`; `sftp:host=example.org,user=me` is `example.org`.
fn gvfs_name(path: &Path, share: &impl Fn(&str, &str) -> String) -> String {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let params = name.split_once(':').map_or("", |(_, rest)| rest);
    let value = |key: &str| {
        params.split(',').find_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            (k == key).then(|| percent_decode_str(v).decode_utf8_lossy().into_owned())
        })
    };
    match (value("share"), value("server"), value("host")) {
        (Some(s), Some(server), _) => share(&s, &server),
        (_, Some(host), _) | (_, _, Some(host)) => host,
        _ => name.into_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MOUNTINFO: &str = "\
24 1 259:2 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw
25 24 0:5 / /proc rw,nosuid shared:2 - proc proc rw
26 24 0:22 / /run/user/1000/doc rw,nosuid,nodev,relatime shared:3 - fuse.portal portal rw,user_id=1000
27 24 0:60 / /run/user/1000/gvfs rw,nosuid,nodev,relatime shared:4 - fuse.gvfsd-fuse gvfsd-fuse rw,user_id=1000
28 24 8:17 / /run/media/me/My\\040Stick rw,nosuid,nodev shared:5 - vfat /dev/sdb1 rw
29 24 8:33 / /mnt/backup rw shared:6 - ext4 /dev/sdc1 rw
30 24 0:70 / /home/me/Data rw shared:7 - btrfs /dev/sdd1 rw
31 24 0:71 / /home/me/.cache/x rw shared:8 - ext4 /dev/sde1 rw
32 24 0:72 / /home/me/nas rw shared:9 - fuse.sshfs me@nas:/srv rw,user_id=1000
33 24 0:73 / /srv/export rw shared:10 - nfs4 nas:/export rw
34 24 0:74 / /tmp/.mount_App rw shared:11 - fuse.squashfuse /dev/loop0 rw
35 24 0:75 / /mnt/ram rw shared:12 - tmpfs tmpfs rw
36 24 0:76 / /var/lib/docker/overlay2/x rw shared:13 - overlay overlay rw
37 24 0:77 / /mnt/data2 rw shared:14 - ext4 /dev/sdf1 rw
38 24 0:78 / /mnt/data2 rw shared:15 - ext4 /dev/sdf2 rw
";

    fn owner() -> Owner<'static> {
        Owner {
            user: "me",
            home: Path::new("/home/me"),
            runtime_dir: Some(Path::new("/run/user/1000")),
        }
    }

    fn summary(volumes: &[Volume]) -> Vec<(&str, &str, bool)> {
        volumes
            .iter()
            .map(|v| (v.path.to_str().unwrap(), v.name.as_str(), v.network))
            .collect()
    }

    #[test]
    fn mountinfo_lines_become_mounts_with_their_escapes_undone() {
        let mounts = parse_mountinfo(MOUNTINFO);
        assert_eq!(mounts.len(), 15);
        assert_eq!(
            mounts[4],
            Mount {
                point: PathBuf::from("/run/media/me/My Stick"),
                fstype: "vfat".into(),
                source: "/dev/sdb1".into(),
            }
        );
        // The type comes after the dash, however many optional fields come before it.
        assert_eq!(mounts[2].fstype, "fuse.portal");
        assert!(parse_mountinfo("garbage\n\n").is_empty());
    }

    #[test]
    fn disks_user_mounts_and_network_mounts_are_listed_and_the_rest_is_not() {
        let mounts = parse_mountinfo(MOUNTINFO);
        let found = volumes(
            &mounts,
            &owner(),
            |dir| {
                assert_eq!(dir, Path::new("/run/user/1000/gvfs"));
                vec![
                    PathBuf::from("/run/user/1000/gvfs/smb-share:server=nas,share=docs"),
                    PathBuf::from("/run/user/1000/gvfs/sftp:host=example.org,user=me"),
                ]
            },
            |share, server| format!("{share} on {server}"),
        );
        assert_eq!(
            summary(&found),
            [
                ("/home/me/Data", "Data", false),
                ("/mnt/backup", "backup", false),
                ("/mnt/data2", "data2", false),
                ("/mnt/ram", "ram", false),
                ("/run/media/me/My Stick", "My Stick", false),
                ("/home/me/nas", "nas", true),
                (
                    "/run/user/1000/gvfs/sftp:host=example.org,user=me",
                    "example.org",
                    true
                ),
                (
                    "/run/user/1000/gvfs/smb-share:server=nas,share=docs",
                    "docs on nas",
                    true
                ),
                ("/srv/export", "export", true),
            ]
        );
    }
}
