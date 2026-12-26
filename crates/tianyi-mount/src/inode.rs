//! FUSE 的对象编号和引用生命周期。这里不依赖驱动或 fuser，所有平台都可测试。
use crate::meta::Entry;
use std::collections::HashMap;

/// 根目录的 inode 号（FUSE 协议固定：内核认为 1 就是挂载点本身）
const ROOT_INO: u64 = 1;

/// inode 表上限
const MAX_INODES: usize = 65_536;

/// 一个 inode 的全部信息
#[derive(Clone, Debug)]
pub(crate) struct InodeRecord {
    /// 云端条目快照（大小/时间用于属性与读取边界）
    pub(crate) entry: Entry,
    /// 到该对象的路径段（readdir / list_dir / resolve 都按 `&[String]` 工作）
    pub(crate) segments: Vec<String>,
    /// 父目录的 ino（`..` 用）
    pub(crate) parent: u64,
    /// 内核还没 forget 掉的引用数（0 = 可淘汰）
    lookups: u64,
}

/// inode 表（两向索引，见模块文档）
#[derive(Debug)]
pub(crate) struct InodeTable {
    by_ino: HashMap<u64, InodeRecord>,
    by_id: HashMap<String, u64>,
    next_ino: u64,
}

impl InodeTable {
    pub(crate) fn with_root(root: Entry) -> Self {
        let mut by_id = HashMap::new();
        let mut by_ino = HashMap::new();
        by_id.insert(root.id.clone(), ROOT_INO);
        by_ino.insert(
            ROOT_INO,
            InodeRecord {
                entry: root,
                segments: Vec::new(),
                parent: ROOT_INO,
                lookups: 1,
            },
        );
        Self {
            by_ino,
            by_id,
            next_ino: ROOT_INO + 1,
        }
    }

    pub(crate) fn record(&self, ino: u64) -> Option<&InodeRecord> {
        self.by_ino.get(&ino)
    }

    pub(crate) fn ensure(
        &mut self,
        entry: Entry,
        segments: Vec<String>,
        parent: u64,
        looked_up: bool,
    ) -> u64 {
        let ino = self.upsert(entry, segments, parent, looked_up);
        self.evict_if_needed();
        ino
    }

    /// 登记（或刷新）一个对象，返回它的 ino
    ///
    /// `looked_up` 区分两种来源：`lookup` 要加一次引用，`readdir` 只是「顺便建表」
    /// （内核还没有引用它，随时可以淘汰）。
    fn upsert(&mut self, entry: Entry, segments: Vec<String>, parent: u64, looked_up: bool) -> u64 {
        if let Some(&ino) = self.by_id.get(&entry.id) {
            if let Some(rec) = self.by_ino.get_mut(&ino) {
                if looked_up {
                    rec.lookups = rec.lookups.saturating_add(1);
                }
                // 路径与属性总是以最新一次解析为准：远端改名/改大小后，同一个 id 的
                // ino 保持不变，但路径段与大小要跟着更新。
                rec.segments = segments;
                rec.parent = parent;
                rec.entry = entry;
            }
            return ino;
        }
        let ino = self.next_ino;
        self.next_ino = self.next_ino.saturating_add(1);
        self.by_id.insert(entry.id.clone(), ino);
        self.by_ino.insert(
            ino,
            InodeRecord {
                entry,
                segments,
                parent,
                lookups: u64::from(looked_up),
            },
        );
        ino
    }

    /// 引用归零就忘掉它（根永远留着）
    pub(crate) fn forget(&mut self, ino: u64, nlookup: u64) {
        if ino == ROOT_INO {
            return;
        }
        let remove = match self.by_ino.get_mut(&ino) {
            Some(rec) => {
                rec.lookups = rec.lookups.saturating_sub(nlookup);
                rec.lookups == 0
            }
            None => false,
        };
        if remove {
            if let Some(rec) = self.by_ino.remove(&ino) {
                self.by_id.remove(&rec.entry.id);
            }
        }
    }

    /// 超上限时按「引用为 0」淘汰，直到回到一半
    ///
    /// 只动引用为 0 的条目：内核还引用着的 ino 一旦消失，之后的 `getattr` 就只能报
    /// ENOENT，用户态会看到 ESTALE。引用数大于 0 的条目全部保留，所以表的实际规模受
    /// 「内核持有的对象数」支配，而不是本表的硬上限。
    fn evict_if_needed(&mut self) {
        if self.by_ino.len() <= MAX_INODES {
            return;
        }
        let excess = self.by_ino.len().saturating_sub(MAX_INODES / 2);
        let victims: Vec<u64> = self
            .by_ino
            .iter()
            .filter(|(ino, rec)| **ino != ROOT_INO && rec.lookups == 0)
            .map(|(ino, _)| *ino)
            .take(excess)
            .collect();
        for ino in victims {
            if let Some(rec) = self.by_ino.remove(&ino) {
                self.by_id.remove(&rec.entry.id);
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn test_entry(id: &str, name: &str, is_dir: bool, size: u64) -> Entry {
    Entry {
        id: id.to_string(),
        name: name.to_string(),
        raw_name: name.to_string(),
        is_dir,
        size,
        created: std::time::SystemTime::UNIX_EPOCH,
        modified: std::time::SystemTime::UNIX_EPOCH,
    }
}

#[cfg(test)]
mod tests {
    use super::test_entry as entry;
    use super::*;

    fn table() -> InodeTable {
        InodeTable::with_root(entry("-11", "", true, 0))
    }

    #[test]
    fn root_is_inode_one_pointing_at_itself() {
        let t = table();
        let root = t.record(ROOT_INO).expect("根必须在表里");
        assert!(root.segments.is_empty());
        assert_eq!(root.parent, ROOT_INO, ".. 指向自己");
        assert_eq!(t.by_id.get("-11"), Some(&ROOT_INO));
    }

    #[test]
    fn same_cloud_id_keeps_one_ino_and_refreshes_its_path() {
        let mut t = table();
        let a = t.ensure(
            entry("f1", "a.txt", false, 4),
            vec!["a.txt".into()],
            ROOT_INO,
            true,
        );
        assert_ne!(a, ROOT_INO, "根保留 1，其它对象必须往上排");
        let b = t.upsert(
            entry("f1", "a.txt", false, 9),
            vec!["dir".into(), "a.txt".into()],
            ROOT_INO,
            true,
        );
        assert_eq!(a, b, "同一个云端 id 必须复用同一个 ino");
        let rec = t.by_ino.get(&a).expect("还在表里");
        assert_eq!(rec.segments, vec!["dir".to_string(), "a.txt".to_string()]);
        assert_eq!(rec.entry.size, 9, "属性以最新一次解析为准");
        assert_eq!(rec.lookups, 2, "两次 lookup 就是两次引用");
    }

    #[test]
    fn readdir_registration_takes_no_reference() {
        let mut t = table();
        let ino = t.upsert(entry("d1", "d", true, 0), vec!["d".into()], ROOT_INO, false);
        assert_eq!(t.by_ino.get(&ino).expect("在表里").lookups, 0);
    }

    #[test]
    fn forget_removes_the_entry_once_the_last_reference_is_gone() {
        let mut t = table();
        let ino = t.upsert(
            entry("f2", "b.txt", false, 1),
            vec!["b.txt".into()],
            ROOT_INO,
            true,
        );
        t.forget(ino, 1);
        assert!(!t.by_ino.contains_key(&ino), "引用归零必须移除");
        assert!(!t.by_id.contains_key("f2"), "反查表也要清掉");
    }

    #[test]
    fn forget_keeps_the_entry_while_references_remain() {
        let mut t = table();
        let ino = t.upsert(
            entry("f3", "c.txt", false, 1),
            vec!["c.txt".into()],
            ROOT_INO,
            true,
        );
        t.upsert(
            entry("f3", "c.txt", false, 1),
            vec!["c.txt".into()],
            ROOT_INO,
            true,
        );
        t.forget(ino, 1);
        assert_eq!(t.by_ino.get(&ino).expect("还在").lookups, 1);
        // 多减也不能 panic / 下溢
        t.forget(ino, 99);
        assert!(!t.by_ino.contains_key(&ino));
    }

    #[test]
    fn root_is_never_forgotten() {
        let mut t = table();
        t.forget(ROOT_INO, 5);
        assert!(t.by_ino.contains_key(&ROOT_INO), "根不参与引用计数淘汰");
    }

    #[test]
    fn eviction_never_drops_referenced_inodes() {
        let mut t = table();
        let hot = t.upsert(
            entry("hot", "hot", false, 1),
            vec!["hot".into()],
            ROOT_INO,
            true,
        );
        for i in 0..(MAX_INODES + 32) {
            let name = format!("c{i}");
            t.upsert(
                entry(&name, &name, false, 0),
                vec![name.clone()],
                ROOT_INO,
                false,
            );
        }
        t.evict_if_needed();
        assert!(t.by_ino.contains_key(&hot), "被内核引用的 ino 不能被淘汰");
        assert!(t.by_ino.contains_key(&ROOT_INO));
        assert!(t.by_ino.len() <= MAX_INODES, "淘汰后必须回到上限内");
    }

    #[test]
    fn eviction_is_a_no_op_below_the_cap() {
        let mut t = table();
        t.upsert(
            entry("f9", "z", false, 0),
            vec!["z".into()],
            ROOT_INO,
            false,
        );
        let before = t.by_ino.len();
        t.evict_if_needed();
        assert_eq!(t.by_ino.len(), before);
    }
}
