//! Owner, rights and further attributes of a file.

use std::{
    collections::BTreeMap,
    ffi::{CStr, CString},
    fs::{File, Permissions},
    io,
    os::unix::fs::{MetadataExt as _, PermissionsExt as _, fchown},
};

use rustix::{
    fs::{XattrFlags, fgetxattr, flistxattr, fremovexattr, fsetxattr},
    io::Errno,
};

/// The most bytes that Linux allows for the names of all attributes and for one value.
const LONGEST: usize = 64 * 1024;

/// The kernel calculates these from the content, so another file has its own.
const FROM_CONTENT: [&CStr; 2] = [c"security.ima", c"security.evm"];

/// Everything beside the content that a new file has to take over from an old one.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Rights {
    owner: u32,
    group: u32,
    mode: u32,
    /// The extended attributes. Access lists of Linux and of NFSv4 are among them.
    attributes: BTreeMap<CString, Vec<u8>>,
}

impl Rights {
    pub(crate) fn of(file: &File) -> io::Result<Self> {
        let metadata = file.metadata()?;
        Ok(Self {
            owner: metadata.uid(),
            group: metadata.gid(),
            mode: metadata.mode() & 0o7777,
            attributes: attributes(file)?,
        })
    }

    pub(crate) fn is_read_only(&self) -> bool {
        self.mode & 0o222 == 0
    }

    /// Gives all this to a new file, or fails if anything of it is different then.
    pub(crate) fn give_to(&self, new: &File) -> io::Result<()> {
        let created = Self::of(new)?;
        if (created.owner, created.group) != (self.owner, self.group) {
            fchown(new, Some(self.owner), Some(self.group))?;
        }
        // The directory can give every new file an access list.
        for name in created.attributes.keys() {
            if gives_rights(name) && !self.attributes.contains_key(name) {
                fremovexattr(new, name)?;
            }
        }
        // With a POSIX access list the group bits are a mask. Until the list
        // supplies the actual rights, even "other" could let a denied user in.
        let mode = if self.attributes.contains_key(c"system.posix_acl_access") {
            self.mode & !0o077
        } else {
            self.mode
        };
        new.set_permissions(Permissions::from_mode(mode))?;
        let created = attributes(new)?;
        for (name, value) in &self.attributes {
            if created.get(name) != Some(value) {
                fsetxattr(new, name, value, XattrFlags::empty())?;
            }
        }
        match self.difference(&Self::of(new)?) {
            None => Ok(()),
            Some(what) => Err(io::Error::other(format!("{what} is different"))),
        }
    }

    /// What a new file did not take over.
    fn difference(&self, new: &Self) -> Option<String> {
        if (self.owner, self.group) != (new.owner, new.group) {
            return Some("the owner".into());
        }
        if self.mode != new.mode {
            return Some("the mode".into());
        }
        let lost = self
            .attributes
            .iter()
            .find(|(name, value)| new.attributes.get(*name) != Some(*value));
        let added = new
            .attributes
            .iter()
            .find(|(name, _)| gives_rights(name) && !self.attributes.contains_key(*name));
        let (name, _) = lost.or(added)?;
        Some(format!("the attribute {}", name.to_string_lossy()))
    }
}

/// Whether an attribute says who may use the file.
fn gives_rights(name: &CStr) -> bool {
    name.to_bytes().starts_with(b"system.")
}

fn attributes(file: &File) -> io::Result<BTreeMap<CString, Vec<u8>>> {
    let mut buffer = vec![0; LONGEST];
    let length = match flistxattr(file, &mut buffer) {
        Ok(length) => length,
        // The file system has no attributes.
        Err(Errno::NOTSUP) => 0,
        Err(error) => return Err(error.into()),
    };
    let names: Vec<CString> = buffer[..length]
        .split_inclusive(|byte| *byte == 0)
        .filter_map(|name| Some(CStr::from_bytes_with_nul(name).ok()?.to_owned()))
        .filter(|name| !FROM_CONTENT.contains(&name.as_c_str()))
        .collect();
    let mut attributes = BTreeMap::new();
    for name in names {
        match fgetxattr(file, &name, &mut buffer) {
            Ok(length) => {
                attributes.insert(name, buffer[..length].to_vec());
            }
            // Another program just took it away.
            Err(Errno::NODATA) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(attributes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rights(attributes: &[(&CStr, &str)]) -> Rights {
        let attributes = attributes.iter();
        Rights {
            owner: 1000,
            group: 1000,
            mode: 0o640,
            attributes: attributes
                .map(|(name, value)| ((*name).to_owned(), value.as_bytes().to_vec()))
                .collect(),
        }
    }

    #[test]
    fn the_group_cannot_use_the_mask_before_the_access_list_is_set() {
        let new = tempfile::tempfile().unwrap();
        let mut old = Rights::of(&new).unwrap();
        old.mode = 0o644;
        // An invalid list stops the copy just after the mode was set.
        old.attributes
            .insert(c"system.posix_acl_access".into(), vec![0]);
        old.give_to(&new).unwrap_err();
        assert_eq!(Rights::of(&new).unwrap().mode, 0o600);
    }

    #[test]
    fn every_attribute_and_every_access_list_has_to_be_the_same() {
        let nfs = c"system.nfs4_acl";
        let old = rights(&[(nfs, "read"), (c"user.note", "rig")]);
        let missing = |attributes: &[_]| old.difference(&rights(attributes));
        assert_eq!(missing(&[(nfs, "read"), (c"user.note", "rig")]), None);
        for other in [
            vec![(c"user.note", "rig")],
            vec![(nfs, "write"), (c"user.note", "rig")],
        ] {
            assert_eq!(missing(&other).unwrap(), "the attribute system.nfs4_acl");
        }
        assert_eq!(
            missing(&[(nfs, "read")]).unwrap(),
            "the attribute user.note"
        );
        // A label that the system gives to a new file takes no right away.
        let with = |name| rights(&[]).difference(&rights(&[(name, "new")]));
        assert_eq!(with(nfs).unwrap(), "the attribute system.nfs4_acl");
        assert_eq!(with(c"security.selinux"), None);
        let other_mode = Rights {
            mode: 0o644,
            ..rights(&[])
        };
        assert_eq!(rights(&[]).difference(&other_mode).unwrap(), "the mode");
    }
}
