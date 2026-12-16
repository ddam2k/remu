use super::{MAX_GRUB, Partition};
use anyhow::{Result, ensure};
use ext4_view::{Ext4, Ext4Error};
use lamxfs::{Error as XfsError, Inode, Path, Xfs};
use std::io::{self, Read};

pub(super) enum BootFs {
    Ext4(Ext4),
    Xfs(Box<Xfs<Partition>>),
}

impl BootFs {
    pub(super) fn load(partition: Partition) -> Result<Option<Self>> {
        let mut magic = [0; 4];
        partition.read_at(0, &mut magic)?;
        if &magic == b"XFSB" {
            let len = partition.len;
            Ok(Some(Self::Xfs(Box::new(Xfs::open(partition, len)?))))
        } else {
            Ok(Ext4::load(Box::new(partition)).ok().map(Self::Ext4))
        }
    }

    pub(super) fn read_config(&mut self, path: &str) -> Result<Option<String>> {
        let Some((len, file)) = self.open_file(path)? else {
            return Ok(None);
        };
        ensure!(
            len <= MAX_GRUB,
            "invalid size for boot configuration {path}"
        );
        let mut contents = String::new();
        file.take(MAX_GRUB + 1).read_to_string(&mut contents)?;
        ensure!(contents.len() as u64 == len, "invalid length for {path}");
        Ok(Some(contents))
    }

    pub(super) fn open_file(&mut self, path: &str) -> Result<Option<(u64, Box<dyn Read + '_>)>> {
        match self {
            Self::Ext4(fs) => match fs.metadata(path) {
                Ok(info) => {
                    ensure!(
                        info.file_type().is_regular_file(),
                        "invalid boot file {path}"
                    );
                    Ok(Some((info.len(), Box::new(fs.open(path)?))))
                }
                Err(Ext4Error::NotFound) => Ok(None),
                Err(error) => Err(error.into()),
            },
            Self::Xfs(fs) => match fs.resolve(Path::new(path.as_bytes())) {
                Ok(inode) => {
                    let info = fs.metadata(&inode)?;
                    ensure!(info.is_file(), "invalid boot file {path}");
                    Ok(Some((
                        info.size(),
                        Box::new(XfsFile {
                            fs,
                            inode,
                            offset: 0,
                        }),
                    )))
                }
                Err(XfsError::NotFound { .. }) => Ok(None),
                Err(error) => Err(error.into()),
            },
        }
    }

    pub(super) fn bls_names(&mut self, path: &str) -> Result<Vec<String>> {
        let mut names = Vec::new();
        let mut collect = |name: &[u8]| {
            if let Some(id) = std::str::from_utf8(name)
                .ok()
                .and_then(|name| name.strip_suffix(".conf"))
            {
                ensure!(
                    !id.is_empty()
                        && id
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || b"._-+~^".contains(&byte)),
                    "unsupported BLS entry filename"
                );
                names.push(id.to_owned());
                ensure!(names.len() <= 128, "too many BLS entries");
            }
            Ok(())
        };
        match self {
            Self::Ext4(fs) => {
                for entry in fs.read_dir(path)? {
                    collect(entry?.file_name().as_ref())?;
                }
            }
            Self::Xfs(fs) => {
                for entry in fs.read_dir(Path::new(path.as_bytes()))? {
                    collect(&entry.name)?;
                }
            }
        }
        Ok(names)
    }
}

struct XfsFile<'a> {
    fs: &'a mut Xfs<Partition>,
    inode: Inode,
    offset: u64,
}

impl Read for XfsFile<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let size = self
            .fs
            .read_file_at(&self.inode, self.offset, bytes)
            .map_err(io::Error::other)?;
        self.offset += size as u64;
        Ok(size)
    }
}
