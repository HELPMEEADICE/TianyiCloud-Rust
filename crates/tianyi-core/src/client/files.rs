//! 文件、批量任务、空间和容量端点。
use super::TianyiClient;
use crate::models::*;
use crate::{Error, Result};
use std::collections::{HashMap, HashSet};
use std::time::Duration;

#[derive(Clone, Copy)]
enum Listing<'a> {
    Folder(&'a str),
    Search(&'a str),
}

impl Listing<'_> {
    fn parent(self, id: &str) -> String {
        // 旧版搜索结果使用对象 ID 占位，不能据此推导真实父目录。
        match self {
            Self::Folder(parent) => parent.to_owned(),
            Self::Search(_) => id.to_owned(),
        }
    }

    fn append(self, page: FileListAo, items: &mut Vec<FileObject>) {
        items.reserve(page.file_list.len() + page.folder_list.len());
        for f in page.file_list {
            let id = f.id.into_string();
            items.push(FileObject {
                parent_id: self.parent(&id),
                id,
                name: f.name,
                size: f.size,
                md5: f.md5,
                is_dir: false,
                last_op_time: f.last_op_time,
                create_date: f.create_date,
                thumb: f.icon.small_url,
            });
        }
        for d in page.folder_list {
            let id = d.id.into_string();
            items.push(FileObject {
                parent_id: self.parent(&id),
                id,
                name: d.name,
                is_dir: true,
                last_op_time: d.last_op_time,
                create_date: d.create_date,
                ..Default::default()
            });
        }
    }
}

impl TianyiClient {
    /// 获取文件列表
    pub async fn list_files(&self, folder_id: &str) -> Result<Vec<FileObject>> {
        self.listing(Listing::Folder(folder_id)).await
    }

    /// 搜索文件
    pub async fn search_files(&self, keyword: &str) -> Result<Vec<FileObject>> {
        self.listing(Listing::Search(keyword)).await
    }

    async fn listing(&self, query: Listing<'_>) -> Result<Vec<FileObject>> {
        let mut params = HashMap::from([
            ("fileType".into(), "0".into()),
            ("recursive".into(), "0".into()),
            ("iconOption".into(), "5".into()),
        ]);
        let (family, endpoint, page_size) = {
            let account = crate::lock_or_recover(&self.account);
            let family = account.is_family();
            if family {
                params.insert("familyId".into(), account.family_id.clone());
            }
            let (endpoint, size) = match query {
                Listing::Folder(id) => {
                    params.insert("folderId".into(), id.to_owned());
                    params.insert("mediaAttr".into(), "0".into());
                    params.insert("orderBy".into(), account.order_by.clone());
                    params.insert(
                        "descending".into(),
                        (account.order_direction == "desc").to_string(),
                    );
                    ("listFiles", 1000usize)
                }
                Listing::Search(keyword) => {
                    params.insert("searchValue".into(), keyword.to_owned());
                    params.insert("orderBy".into(), "lastOpTime".into());
                    params.insert("descending".into(), "true".into());
                    ("searchFiles", 60)
                }
            };
            (family, endpoint, size)
        };
        let prefix = if family { "family/file/" } else { "" };
        let url = format!("{}/{prefix}{endpoint}.action", self.api_url());
        params.insert("pageSize".into(), page_size.to_string());
        let mut all = Vec::new();
        let mut seen = HashSet::new();
        for number in 1u64.. {
            params.insert("pageNum".into(), number.to_string());
            let text = self.signed_get_json(&url, &params, family).await?;
            let resp: Cloud189FilesResp = serde_json::from_str(&text)
                .map_err(|e| Error::Api(crate::error::response_error("listing", &e)))?;
            let page = resp.file_list_ao;
            if page.file_list.iter().any(|file| file.size < 0) {
                return Err(Error::Api("目录项包含负文件大小".into()));
            }
            let finished =
                page.count == 0 || page.file_list.len() + page.folder_list.len() < page_size;
            let start = all.len();
            query.append(page, &mut all);
            if finished {
                break;
            }
            // 服务端忽略 pageNum 时不能不断追加同一批对象。保留重叠页的原始顺序，
            // 只有满页完全没有新的 (类型, ID) 时才报错，不按显示名去重。
            let before = seen.len();
            seen.extend(
                all[start..]
                    .iter()
                    .map(|item| (item.is_dir, item.id.clone())),
            );
            if seen.len() == before {
                return Err(Error::Api("服务端重复返回同一批目录项".into()));
            }
        }
        Ok(all)
    }

    /// 获取下载直链
    pub async fn get_download_url(&self, file_id: &str) -> Result<String> {
        let is_family = self.is_family();
        let mut params = HashMap::new();
        params.insert("fileId".to_string(), file_id.to_string());
        if is_family {
            params.insert("familyId".to_string(), self.family_id());
        } else {
            params.insert("dt".to_string(), "3".to_string());
            params.insert("flag".to_string(), "1".to_string());
        }

        let url = if is_family {
            format!("{}/family/file/getFileDownloadUrl.action", self.api_url())
        } else {
            format!("{}/getFileDownloadUrl.action", self.api_url())
        };

        let text = self.signed_get_json(&url, &params, is_family).await?;
        let resp: DownloadUrlResp = serde_json::from_str(&text)
            .map_err(|e| Error::Api(crate::error::response_error("dl url", &e)))?;
        let mut dl = resp.file_download_url;
        dl = dl.replace("&amp;", "&");
        if dl.starts_with("http://") {
            dl = format!("https://{}", &dl[7..]);
        }
        Ok(dl)
    }

    /// 创建文件夹
    pub async fn create_folder(&self, parent_id: &str, name: &str) -> Result<FolderObject> {
        let is_family = self.is_family();
        let mut params = HashMap::new();
        params.insert("folderName".to_string(), name.to_string());
        params.insert("relativePath".to_string(), String::new());
        if is_family {
            params.insert("familyId".to_string(), self.family_id());
            params.insert("parentId".to_string(), parent_id.to_string());
        } else {
            params.insert("parentFolderId".to_string(), parent_id.to_string());
        }
        let base = self.api_url();
        let url = if is_family {
            format!("{base}/family/file/createFolder.action")
        } else {
            format!("{base}/createFolder.action")
        };
        let text = self.signed_get_json_once(&url, &params, is_family).await?;
        let resp: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| Error::Api(crate::error::response_error("folder", &e)))?;
        // 与目录列表共用 ID 解析规则，避免数字 ID 被当成空的下级 parentFolderId。
        let id: Cloud189Id = serde_json::from_value(resp["id"].clone())
            .map_err(|e| Error::Api(crate::error::response_error("新建目录 ID", &e)))?;
        let id = id.as_string();
        if id.trim().is_empty() {
            return Err(Error::Api(format!("创建文件夹「{name}」返回了空 ID")));
        }
        Ok(FolderObject {
            id,
            name: name.to_string(),
            parent_id: resp["parentId"].as_i64().unwrap_or(0),
            is_dir: true,
            last_op_time: resp["lastOpTime"].as_str().unwrap_or("").to_string(),
            create_date: resp["createDate"].as_str().unwrap_or("").to_string(),
        })
    }

    /// 批量任务（MOVE/COPY/DELETE）
    async fn create_batch_task(
        &self,
        task_type: &str,
        target_folder_id: &str,
        tasks: &[BatchTaskInfo],
    ) -> Result<String> {
        let is_family = self.is_family();
        let task_infos = serde_json::to_string(tasks)?;
        let mut form: Vec<(&str, String)> =
            vec![("type", task_type.to_string()), ("taskInfos", task_infos)];
        if !target_folder_id.is_empty() {
            form.push(("targetFolderId", target_folder_id.to_string()));
        }
        if is_family {
            form.push(("familyId", self.family_id()));
        }

        let url = format!("{}/batch/createBatchTask.action", self.api_url());
        let text = self.signed_post_form(&url, &form, is_family).await?;
        let resp: CreateBatchTaskResp = serde_json::from_str(&text)
            .map_err(|e| Error::Api(crate::error::response_error("task", &e)))?;
        Ok(resp.task_id)
    }

    /// 检查批量任务状态
    async fn check_batch_task(&self, task_type: &str, task_id: &str) -> Result<BatchTaskStateResp> {
        let is_family = self.is_family();
        let form: Vec<(&str, String)> = vec![
            ("type", task_type.to_string()),
            ("taskId", task_id.to_string()),
        ];
        let url = format!("{}/batch/checkBatchTask.action", self.api_url());
        let text = self.signed_post_form(&url, &form, is_family).await?;
        let resp: BatchTaskStateResp = serde_json::from_str(&text)
            .map_err(|e| Error::Api(crate::error::response_error("task state", &e)))?;
        Ok(resp)
    }

    /// 等待批量任务完成
    pub async fn wait_batch_task(
        &self,
        task_type: &str,
        task_id: &str,
        interval: Duration,
    ) -> Result<()> {
        loop {
            let state = self.check_batch_task(task_type, task_id).await?;
            match state.task_status {
                2 => return Err(Error::Api("conflict with target object".into())),
                4 => return Ok(()),
                _ => {}
            }
            tokio::time::sleep(interval).await;
        }
    }

    /// 删除文件（到回收站）
    pub async fn delete(&self, obj: &FileObject) -> Result<()> {
        let tasks = vec![BatchTaskInfo::new(&obj.id, &obj.name, obj.is_dir)];
        let task_id = self.create_batch_task("DELETE", "", &tasks).await?;
        self.wait_batch_task("DELETE", &task_id, Duration::from_millis(200))
            .await
    }

    /// 永久删除（清空回收站中指定文件）
    pub async fn delete_permanent(&self, obj: &FileObject) -> Result<()> {
        let tasks = vec![BatchTaskInfo::new(&obj.id, &obj.name, obj.is_dir)];
        let task_id = self.create_batch_task("CLEAR_RECYCLE", "", &tasks).await?;
        self.wait_batch_task("CLEAR_RECYCLE", &task_id, Duration::from_millis(200))
            .await
    }

    /// 重命名
    pub async fn rename(&self, obj: &FileObject, new_name: &str) -> Result<()> {
        let is_family = self.is_family();
        let mut params = HashMap::new();
        if is_family {
            params.insert("familyId".to_string(), self.family_id());
        }
        let (endpoint, id_key, name_key) = if obj.is_dir {
            ("renameFolder.action", "folderId", "destFolderName")
        } else {
            ("renameFile.action", "fileId", "destFileName")
        };
        params.insert(id_key.to_string(), obj.id.clone());
        params.insert(name_key.to_string(), new_name.to_string());

        let url = if is_family {
            format!("{}/family/file/{}", self.api_url(), endpoint)
        } else {
            format!("{}/{}", self.api_url(), endpoint)
        };
        self.signed_get_json_once(&url, &params, is_family).await?;
        Ok(())
    }

    /// 移动
    pub async fn move_to(&self, src: &FileObject, dst_folder_id: &str) -> Result<()> {
        let tasks = vec![BatchTaskInfo::new(&src.id, &src.name, src.is_dir)];
        let task_id = self
            .create_batch_task("MOVE", dst_folder_id, &tasks)
            .await?;
        self.wait_batch_task("MOVE", &task_id, Duration::from_millis(400))
            .await
    }

    /// 复制
    pub async fn copy_to(&self, src: &FileObject, dst_folder_id: &str) -> Result<()> {
        let tasks = vec![BatchTaskInfo::new(&src.id, &src.name, src.is_dir)];
        let task_id = self
            .create_batch_task("COPY", dst_folder_id, &tasks)
            .await?;
        self.wait_batch_task("COPY", &task_id, Duration::from_secs(1))
            .await
    }

    /// 获取容量信息
    pub async fn get_capacity(&self) -> Result<CapacityResp> {
        let url = format!("{}/portal/getUserSizeInfo.action", self.api_url());
        let text = self.signed_get_json(&url, &HashMap::new(), false).await?;
        let resp: CapacityResp = serde_json::from_str(&text)
            .map_err(|e| Error::Api(crate::error::response_error("capacity", &e)))?;
        Ok(resp)
    }

    /// 获取家庭云列表
    pub async fn get_family_list(&self) -> Result<Vec<FamilyInfo>> {
        let url = format!("{}/family/manage/getFamilyList.action", self.api_url());
        let text = self.signed_get_json(&url, &HashMap::new(), true).await?;
        let resp: FamilyListResp = serde_json::from_str(&text)
            .map_err(|e| Error::Api(crate::error::response_error("family list", &e)))?;
        Ok(resp.family_info_resp)
    }

    /// 自动获取家庭云 ID（优先匹配登录名，否则取第一个）
    pub async fn ensure_family_id(&self) -> Result<String> {
        let existing = self.family_id();
        if !existing.is_empty() {
            return Ok(existing);
        }
        let infos = self.get_family_list().await?;
        if infos.is_empty() {
            return Err(Error::Api("无法获取家庭云，请手动配置 family_id".into()));
        }
        let login_name = self.token().login_name;
        // 优先匹配 remarkName 包含 loginName 前缀（如手机号）
        let mut chosen = None;
        for info in &infos {
            if !login_name.is_empty() && info.remark_name.contains(login_name.trim()) {
                chosen = Some(info.family_id);
                break;
            }
        }
        let id = chosen.unwrap_or(infos[0].family_id).to_string();
        self.set_account(|acc| acc.family_id = id.clone());
        Ok(id)
    }

    /// 获取当前用户信息（用于登录态检查）
    pub async fn get_user_info(&self) -> Result<String> {
        let url = format!("{}/getUserInfo.action", self.api_url());
        let text = self.signed_get_json(&url, &HashMap::new(), false).await?;
        Ok(text)
    }
}
