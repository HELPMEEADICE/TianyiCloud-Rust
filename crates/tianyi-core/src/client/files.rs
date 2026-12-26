//! 文件、批量任务、空间和容量端点。
use super::{consts, TianyiClient};
use crate::models::*;
use crate::{Error, Result};
use std::collections::HashMap;
use std::time::Duration;

impl TianyiClient {
    /// 获取文件列表
    pub async fn list_files(&self, folder_id: &str) -> Result<Vec<FileObject>> {
        let mut all = Vec::new();
        let is_family = self.is_family();
        let page_size = 1000i64;
        let mut page_num = 1i64;

        loop {
            let mut params = HashMap::new();
            params.insert("folderId".to_string(), folder_id.to_string());
            params.insert("fileType".to_string(), "0".to_string());
            params.insert("mediaAttr".to_string(), "0".to_string());
            params.insert("iconOption".to_string(), "5".to_string());
            params.insert("pageNum".to_string(), page_num.to_string());
            params.insert("pageSize".to_string(), page_size.to_string());
            params.insert("orderBy".to_string(), self.account().order_by.clone());
            params.insert(
                "descending".to_string(),
                if self.account().order_direction == "desc" {
                    "true".to_string()
                } else {
                    "false".to_string()
                },
            );
            if is_family {
                params.insert("familyId".to_string(), self.account().family_id.clone());
                params.insert("recursive".to_string(), "0".to_string());
            } else {
                params.insert("recursive".to_string(), "0".to_string());
            }

            let url = if is_family {
                format!("{}/family/file/listFiles.action", consts::API_URL)
            } else {
                format!("{}/listFiles.action", consts::API_URL)
            };

            let text = match self.signed_get_json(&url, params, is_family).await {
                Ok(t) => t,
                Err(Error::Session(_)) => {
                    // 标记会话失效，由上层统一刷新；这里直接返回错误，
                    // 调用方（ApiClient）会处理刷新重试
                    return Err(Error::Session("session invalid".into()));
                }
                Err(e) => return Err(e),
            };

            let resp: Cloud189FilesResp =
                serde_json::from_str(&text).map_err(|e| Error::Api(format!("parse list: {e}")))?;

            let count = resp.file_list_ao.count;
            for f in &resp.file_list_ao.file_list {
                all.push(FileObject {
                    id: f.id.as_string(),
                    name: f.name.clone(),
                    size: f.size,
                    md5: f.md5.clone(),
                    parent_id: folder_id.to_string(),
                    is_dir: false,
                    last_op_time: f.last_op_time.clone(),
                    create_date: f.create_date.clone(),
                    thumb: f.icon.small_url.clone(),
                });
            }
            for d in &resp.file_list_ao.folder_list {
                all.push(FileObject {
                    id: d.id.as_string(),
                    name: d.name.clone(),
                    size: 0,
                    md5: String::new(),
                    parent_id: folder_id.to_string(),
                    is_dir: true,
                    last_op_time: d.last_op_time.clone(),
                    create_date: d.create_date.clone(),
                    thumb: String::new(),
                });
            }

            let page_count =
                resp.file_list_ao.folder_list.len() + resp.file_list_ao.file_list.len();
            if count == 0 || page_count < page_size as usize {
                break;
            }
            page_num += 1;
        }
        Ok(all)
    }

    /// 获取下载直链
    pub async fn get_download_url(&self, file_id: &str) -> Result<String> {
        let is_family = self.is_family();
        let mut params = HashMap::new();
        params.insert("fileId".to_string(), file_id.to_string());
        if is_family {
            params.insert("familyId".to_string(), self.account().family_id.clone());
        } else {
            params.insert("dt".to_string(), "3".to_string());
            params.insert("flag".to_string(), "1".to_string());
        }

        let url = if is_family {
            format!("{}/family/file/getFileDownloadUrl.action", consts::API_URL)
        } else {
            format!("{}/getFileDownloadUrl.action", consts::API_URL)
        };

        let text = self.signed_get_json(&url, params, is_family).await?;
        let resp: DownloadUrlResp =
            serde_json::from_str(&text).map_err(|e| Error::Api(format!("parse dl url: {e}")))?;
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
            params.insert("familyId".to_string(), self.account().family_id.clone());
            params.insert("parentId".to_string(), parent_id.to_string());
        } else {
            params.insert("parentFolderId".to_string(), parent_id.to_string());
        }
        #[cfg(test)]
        let base = &self.api_base;
        #[cfg(not(test))]
        let base = consts::API_URL;
        let url = if is_family {
            format!("{base}/family/file/createFolder.action")
        } else {
            format!("{base}/createFolder.action")
        };
        let text = self.signed_get_json(&url, params, is_family).await?;
        let resp: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| Error::Api(format!("parse folder: {e}")))?;
        // 与目录列表共用 ID 解析规则，避免数字 ID 被当成空的下级 parentFolderId。
        let id: Cloud189Id = serde_json::from_value(resp["id"].clone())
            .map_err(|e| Error::Api(format!("创建文件夹「{name}」返回的 ID 无效: {e}")))?;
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
            form.push(("familyId", self.account().family_id.clone()));
        }

        let url = format!("{}/batch/createBatchTask.action", consts::API_URL);
        let text = self.signed_post_form(&url, &form, is_family).await?;
        let resp: CreateBatchTaskResp =
            serde_json::from_str(&text).map_err(|e| Error::Api(format!("parse task: {e}")))?;
        Ok(resp.task_id)
    }

    /// 检查批量任务状态
    async fn check_batch_task(&self, task_type: &str, task_id: &str) -> Result<BatchTaskStateResp> {
        let is_family = self.is_family();
        let form: Vec<(&str, String)> = vec![
            ("type", task_type.to_string()),
            ("taskId", task_id.to_string()),
        ];
        let url = format!("{}/batch/checkBatchTask.action", consts::API_URL);
        let text = self.signed_post_form(&url, &form, is_family).await?;
        let resp: BatchTaskStateResp = serde_json::from_str(&text)
            .map_err(|e| Error::Api(format!("parse task state: {e}")))?;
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
            params.insert("familyId".to_string(), self.account().family_id.clone());
        }
        let (endpoint, id_key, name_key) = if obj.is_dir {
            ("renameFolder.action", "folderId", "destFolderName")
        } else {
            ("renameFile.action", "fileId", "destFileName")
        };
        params.insert(id_key.to_string(), obj.id.clone());
        params.insert(name_key.to_string(), new_name.to_string());

        let url = if is_family {
            format!("{}/family/file/{}", consts::API_URL, endpoint)
        } else {
            format!("{}/{}", consts::API_URL, endpoint)
        };
        self.signed_get_json(&url, params, is_family).await?;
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
        let url = format!("{}/portal/getUserSizeInfo.action", consts::API_URL);
        let text = self.signed_get_json(&url, HashMap::new(), false).await?;
        let resp: CapacityResp =
            serde_json::from_str(&text).map_err(|e| Error::Api(format!("parse capacity: {e}")))?;
        Ok(resp)
    }

    /// 获取家庭云列表
    pub async fn get_family_list(&self) -> Result<Vec<FamilyInfo>> {
        let url = format!("{}/family/manage/getFamilyList.action", consts::API_URL);
        let text = self.signed_get_json(&url, HashMap::new(), true).await?;
        let resp: FamilyListResp = serde_json::from_str(&text)
            .map_err(|e| Error::Api(format!("parse family list: {e}")))?;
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

    /// 搜索文件
    pub async fn search_files(&self, keyword: &str) -> Result<Vec<FileObject>> {
        let is_family = self.is_family();
        let mut all = Vec::new();
        let page_size = 60i64;
        let mut page_num = 1i64;
        loop {
            let mut params = HashMap::new();
            params.insert("pageSize".to_string(), page_size.to_string());
            params.insert("pageNum".to_string(), page_num.to_string());
            params.insert("iconOption".to_string(), "5".to_string());
            params.insert("fileType".to_string(), "0".to_string());
            params.insert("recursive".to_string(), "0".to_string());
            params.insert("orderBy".to_string(), "lastOpTime".to_string());
            params.insert("descending".to_string(), "true".to_string());
            params.insert("searchValue".to_string(), keyword.to_string());
            if is_family {
                params.insert("familyId".to_string(), self.account().family_id.clone());
            }
            let url = if is_family {
                format!("{}/family/file/searchFiles.action", consts::API_URL)
            } else {
                format!("{}/searchFiles.action", consts::API_URL)
            };
            let text = self.signed_get_json(&url, params, is_family).await?;
            let resp: SearchResp = serde_json::from_str(&text)
                .map_err(|e| Error::Api(format!("parse search: {e}")))?;
            let count = resp.file_list_ao.count;
            for f in &resp.file_list_ao.file_list {
                all.push(FileObject {
                    id: f.id.as_string(),
                    name: f.name.clone(),
                    size: f.size,
                    md5: f.md5.clone(),
                    parent_id: f.id.as_string(),
                    is_dir: false,
                    last_op_time: f.last_op_time.clone(),
                    create_date: f.create_date.clone(),
                    thumb: f.icon.small_url.clone(),
                });
            }
            for d in &resp.file_list_ao.folder_list {
                all.push(FileObject {
                    id: d.id.as_string(),
                    name: d.name.clone(),
                    size: 0,
                    md5: String::new(),
                    parent_id: d.id.as_string(),
                    is_dir: true,
                    last_op_time: d.last_op_time.clone(),
                    create_date: d.create_date.clone(),
                    thumb: String::new(),
                });
            }
            let page_count =
                resp.file_list_ao.folder_list.len() + resp.file_list_ao.file_list.len();
            if count == 0 || page_count < page_size as usize {
                break;
            }
            page_num += 1;
        }
        Ok(all)
    }

    /// 获取当前用户信息（用于登录态检查）
    pub async fn get_user_info(&self) -> Result<String> {
        let url = format!("{}/getUserInfo.action", consts::API_URL);
        let text = self.signed_get_json(&url, HashMap::new(), false).await?;
        Ok(text)
    }
}
