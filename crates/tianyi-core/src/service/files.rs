//! 一个路径操作只捕获一次客户端，目录 ID 不跨账号或空间传递。
use super::{CapacityView, CloudService, ListResult, Space};
use crate::{
    cloudpath::{CloudPath, ROOT_FOLDER_ID},
    lock_or_recover,
    models::{FileObject, FolderObject},
    Error, Result, TianyiClient,
};
use std::{
    collections::{HashSet, VecDeque},
    sync::Arc,
};

/// 绑定一次操作的登录与空间。按 ID 访问不重新遍历路径，也不改变前端的排序。
pub struct FileSession<'a> {
    service: Option<&'a CloudService>,
    client: Arc<TianyiClient>,
}

/// 可按选择顺序逐项提交的写操作。目标是已经解析的目录 ID。
pub enum FileChange {
    CopyTo(String),
    MoveTo(String),
    Delete,
}

impl FileSession<'_> {
    /// 已经持有独立视图的调用者负责检查它是否仍属于当前界面。
    pub fn pinned(client: &Arc<TianyiClient>) -> Self {
        Self {
            service: None,
            client: Arc::clone(client),
        }
    }

    fn current(&self) -> Result<&TianyiClient> {
        if self.service.is_some_and(|service| {
            !CloudService::is_current(&lock_or_recover(&service.state), &self.client)
        }) {
            return Err(Error::Session("当前账号或空间已经切换".into()));
        }
        Ok(&self.client)
    }

    async fn read<T, F, Fut>(&self, fetch: F) -> Result<T>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        match self.service {
            Some(service) => service.read_on(&self.client, fetch).await,
            None => self.client.read_with_refresh(fetch).await,
        }
    }

    pub async fn children(&self, folder_id: &str) -> Result<Vec<FileObject>> {
        self.read(|| self.client.list_files(folder_id)).await
    }

    pub async fn search(&self, keyword: &str) -> Result<Vec<FileObject>> {
        self.read(|| self.client.search_files(keyword)).await
    }

    pub async fn download_url(&self, id: &str) -> Result<String> {
        self.read(|| self.client.get_download_url(id)).await
    }

    pub async fn capacity(&self) -> Result<CapacityView> {
        let family = self.client.is_family();
        let cap = self.read(|| self.client.get_capacity()).await?;
        let (space, info) = if family {
            (Space::Family, cap.family_capacity_info)
        } else {
            (Space::Personal, cap.cloud_capacity_info)
        };
        Ok(CapacityView {
            total: info.total_size,
            used: info.used_size,
            free: info.free_size,
            space,
        })
    }

    /// 写请求不进入 read 的重试路径。
    pub async fn change(&self, file: &FileObject, change: &FileChange) -> Result<()> {
        let client = self.current()?;
        match change {
            FileChange::MoveTo(dst) => client.move_to(file, dst).await,
            FileChange::CopyTo(dst) => client.copy_to(file, dst).await,
            FileChange::Delete => client.delete(file).await,
        }
    }

    /// 每次发送之前复核所有权。None 表示视图已失效，已发出的操作不能撤回。
    pub async fn change_batch<'a>(
        &self,
        files: &'a [FileObject],
        change: &FileChange,
        current: impl Fn() -> bool,
    ) -> Option<Vec<(&'a FileObject, Error)>> {
        apply_changes(files, current, |file| self.change(file, change)).await
    }

    async fn list_raw(&self, folder_id: &str) -> Result<Vec<FileObject>> {
        let mut items = self.children(folder_id).await?;
        sort_items(&mut items);
        Ok(items)
    }

    /// 把路径解析成目录 id（逐段列目录比对名称）
    async fn resolve_dir(&self, path: &CloudPath) -> Result<String> {
        let mut folder_id = ROOT_FOLDER_ID.to_string();
        let mut walked = CloudPath::root();
        for seg in path.segments() {
            let listing = self.list_raw(&folder_id).await?;
            walked = walked.child(seg);
            match listing.into_iter().find(|f| f.is_dir && f.name == *seg) {
                Some(dir) => folder_id = dir.id,
                None => return Err(Error::NotFound(format!("目录不存在：{}", walked.display()))),
            }
        }
        Ok(folder_id)
    }

    /// 把路径解析成对象（文件或目录）
    async fn resolve_object(&self, path: &CloudPath) -> Result<FileObject> {
        let parent = path
            .parent()
            .ok_or_else(|| Error::InvalidRequest("根目录不是文件".to_string()))?;
        let name = path.name().unwrap_or_default();
        let parent_id = self.resolve_dir(&parent).await?;
        let listing = self.list_raw(&parent_id).await?;
        listing
            .into_iter()
            .find(|f| f.name == name)
            .ok_or_else(|| Error::NotFound(format!("文件或目录不存在：{}", path.display())))
    }
}

impl CloudService {
    fn files(&self) -> Result<FileSession<'_>> {
        Ok(FileSession {
            service: Some(self),
            client: self.require_client()?,
        })
    }

    /// 列出目录的直接子项。
    pub async fn list_raw(&self, folder_id: &str) -> Result<Vec<FileObject>> {
        self.files()?.list_raw(folder_id).await
    }

    /// 列出目录（路径版本）
    pub async fn list(&self, path: &CloudPath) -> Result<ListResult> {
        let files = self.files()?;
        let folder_id = files.resolve_dir(path).await?;
        let items = files.list_raw(&folder_id).await?;
        Ok(ListResult {
            path: path.clone(),
            folder_id,
            items,
        })
    }

    /// 根目录 ID 可供离线提交的任务使用。
    pub async fn resolve_dir(&self, path: &CloudPath) -> Result<String> {
        if path.is_root() {
            return Ok(ROOT_FOLDER_ID.to_owned());
        }
        self.files()?.resolve_dir(path).await
    }

    /// 把路径解析成文件或目录。
    pub async fn resolve_object(&self, path: &CloudPath) -> Result<FileObject> {
        if path.is_root() {
            return Err(Error::InvalidRequest("根目录不是文件".into()));
        }
        self.files()?.resolve_object(path).await
    }

    /// 仅遍历目录项，不读文件内容。复用列表给出的目录 ID，拒绝异常的重复目录。
    pub async fn walk_files(&self, root_id: &str) -> Result<Vec<(String, FileObject)>> {
        let files = self.files()?;
        let mut visited = HashSet::from([root_id.to_owned()]);
        let mut queue = VecDeque::from([(root_id.to_owned(), String::new())]);
        let mut found = Vec::new();
        while let Some((id, prefix)) = queue.pop_front() {
            for item in files.list_raw(&id).await? {
                let relative = if prefix.is_empty() {
                    item.name.clone()
                } else {
                    format!("{prefix}/{}", item.name)
                };
                if item.is_dir {
                    if !visited.insert(item.id.clone()) {
                        return Err(Error::Api("目录列表含重复目录 ID".into()));
                    }
                    queue.push_back((item.id, relative));
                } else {
                    found.push((relative, item));
                }
            }
        }
        Ok(found)
    }

    /// 新建文件夹（父目录必须已存在）
    pub async fn mkdir(&self, path: &CloudPath) -> Result<FolderObject> {
        let name = path
            .name()
            .ok_or_else(|| Error::InvalidRequest("缺少文件夹名".to_string()))?
            .to_string();
        let parent = path
            .parent()
            .ok_or_else(|| Error::InvalidRequest("不能在根目录上新建目录".to_string()))?;
        let files = self.files()?;
        self.ensure_personal("新建文件夹")?;
        let parent_id = files.resolve_dir(&parent).await?;
        let client = files.current()?;
        client.create_folder(&parent_id, &name).await
    }

    /// 重命名（只改名字，不移动）
    pub async fn rename(&self, path: &CloudPath, new_name: &str) -> Result<()> {
        let new_name = new_name.trim();
        if new_name.is_empty() || new_name.contains('/') {
            return Err(Error::InvalidRequest(format!("非法的目标名：{new_name}")));
        }
        let files = self.files()?;
        let obj = files.resolve_object(path).await?;
        let client = files.current()?;
        client.rename(&obj, new_name).await
    }

    /// 删除（目录会在服务端递归删除，因此必须显式确认递归）
    pub async fn remove(&self, path: &CloudPath, recursive: bool) -> Result<FileObject> {
        let files = self.files()?;
        let obj = files.resolve_object(path).await?;
        if obj.is_dir && !recursive {
            return Err(Error::InvalidRequest(format!(
                "{} 是目录，删除目录需要 --recursive",
                path.display()
            )));
        }
        files.change(&obj, &FileChange::Delete).await?;
        Ok(obj)
    }

    /// 移动到目标目录
    pub async fn move_to(&self, src: &CloudPath, dst_dir: &CloudPath) -> Result<FileObject> {
        self.relocate(src, dst_dir, FileChange::MoveTo).await
    }

    /// 复制到目标目录
    pub async fn copy_to(&self, src: &CloudPath, dst_dir: &CloudPath) -> Result<FileObject> {
        self.relocate(src, dst_dir, FileChange::CopyTo).await
    }

    async fn relocate(
        &self,
        src: &CloudPath,
        dst_dir: &CloudPath,
        change: fn(String) -> FileChange,
    ) -> Result<FileObject> {
        let files = self.files()?;
        let obj = files.resolve_object(src).await?;
        let dst_id = files.resolve_dir(dst_dir).await?;
        files.change(&obj, &change(dst_id)).await?;
        Ok(obj)
    }

    /// 取下载直链（要求是文件）
    pub async fn download_url(&self, path: &CloudPath) -> Result<String> {
        let files = self.files()?;
        let obj = files.resolve_object(path).await?;
        if obj.is_dir {
            return Err(Error::InvalidRequest(format!(
                "{} 是目录，直链只对文件有效",
                path.display()
            )));
        }
        files.download_url(&obj.id).await
    }

    /// 容量（按当前空间取值）
    pub async fn capacity(&self) -> Result<CapacityView> {
        self.files()?.capacity().await
    }

    /// 搜索（服务端搜索，返回文件名匹配项）
    pub async fn search(&self, keyword: &str) -> Result<Vec<FileObject>> {
        let mut items = self.files()?.search(keyword).await?;
        sort_items(&mut items);
        Ok(items)
    }

    /// 对象详情（路径解析 + 带上父目录 id）
    pub async fn info(&self, path: &CloudPath) -> Result<FileObject> {
        self.resolve_object(path).await
    }

    /// 账号可用空间是否还够（上传前预检，只做提示不做拦截）
    pub async fn has_free_space(&self, need: u64) -> bool {
        match self.capacity().await {
            Ok(cap) => cap.free <= 0 || need <= cap.free as u64,
            Err(_) => true,
        }
    }
}

async fn apply_changes<'a, F>(
    files: &'a [FileObject],
    current: impl Fn() -> bool,
    mut send: impl FnMut(&'a FileObject) -> F,
) -> Option<Vec<(&'a FileObject, Error)>>
where
    F: std::future::Future<Output = Result<()>>,
{
    let mut failed = Vec::new();
    for file in files {
        if !current() {
            return None;
        }
        if let Err(error) = send(file).await {
            failed.push((file, error));
        }
    }
    Some(failed)
}

/// 目录优先，同类按名称忽略大小写排序。
pub fn sort_items(items: &mut [FileObject]) {
    items.sort_by(|a, b| {
        b.is_dir.cmp(&a.is_dir).then_with(|| {
            let an = a.name.to_lowercase();
            let bn = b.name.to_lowercase();
            an.cmp(&bn).then_with(|| a.name.cmp(&b.name))
        })
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn batch_writes_continue_in_order_without_replaying_failed_requests() {
        let targets = ["a", "b", "c", "d"].map(|id| FileObject {
            id: id.into(),
            name: format!("{id}.txt"),
            ..Default::default()
        });
        let mut attempts = Vec::new();
        let failed = apply_changes(
            &targets,
            || true,
            |file| {
                attempts.push(file.id.clone());
                std::future::ready(if file.id == "a" || file.id == "c" {
                    Err(Error::Api("offline".into()))
                } else {
                    Ok(())
                })
            },
        )
        .await
        .unwrap()
        .into_iter()
        .map(|(file, error)| format!("{}: {error}", file.name))
        .collect::<Vec<_>>();
        assert_eq!(attempts, ["a", "b", "c", "d"]);
        assert_eq!(
            failed,
            ["a.txt: api error: offline", "c.txt: api error: offline"]
        );
    }

    #[tokio::test]
    async fn changing_view_stops_the_rest_of_a_batch() {
        let sent = std::cell::Cell::new(0);
        let targets = [FileObject::default(), FileObject::default()];
        let result = apply_changes(
            &targets,
            || sent.get() == 0,
            |_| {
                sent.set(sent.get() + 1);
                std::future::ready(Ok(()))
            },
        )
        .await;
        assert!(result.is_none());
        assert_eq!(sent.get(), 1);
    }
}
