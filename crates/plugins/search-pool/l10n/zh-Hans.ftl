search_pool_plugin_title = 增量搜索预设池
search_pool_plugin_description = 将常用搜索条件持久化到本地 SQLite 增量结果池，支持压缩包内逐页标签定位、临时叠层封面与轻量增量刷新
search_pool_empty_title = 此增量搜索预设暂无匹配项
search_pool_empty_body = 按 F5 或右键侧边栏预设执行增量刷新。
search_pool_rename_prompt = 重命名搜索预设 { $name }
search_pool_rename_accept = 重命名
search_pool_rename_placeholder = 新的预设名称
search_pool_menu_refresh = 立即增量刷新
search_pool_menu_rebuild = 强制全量重建
search_pool_menu_rename = 重命名…
search_pool_menu_delete = 删除搜索预设
search_pool_save_title = 保存增量搜索预设
search_pool_save_description = 保存或更新一个本地 SQLite 增量搜索预设（支持 tag:/-tag:/ext:/关键词）并立即触发增量刷新
search_pool_no_root = 无法确定搜索根目录
search_pool_default_name = 搜索预设
search_pool_saved_notice = 已保存增量搜索预设 { $name } 并开始增量更新
search_pool_refresh_title = 刷新增量搜索预设池
search_pool_refresh_description = 按目录修改时间水位线轻量增量刷新指定或全部搜索预设
search_pool_delete_title = 删除增量搜索预设
search_pool_delete_description = 从本地 SQLite 池中删除指定搜索预设及其缓存条目
search_pool_rename_title = 重命名增量搜索预设
search_pool_rename_description = 修改增量搜索预设在侧边栏中显示的名称
search_pool_empty_name = 预设名称不能为空
search_pool_list_title = 列出增量搜索预设
search_pool_list_description = 返回全部增量搜索预设及其条目数与预览摘要
search_pool_new_prompt = 新建增量搜索预设（支持 tag: / -tag: / ext: / 关键词）
search_pool_new_accept = 保存并采集
search_pool_new_placeholder = 例如：tag:fav ext:avif,png 封面
search_pool_sidebar_new = 新建增量搜索预设…
search_pool_context_new = 将此文件夹保存为增量搜索预设…

# draft
search_pool_setting_archive_cache = 在 SQLite 中缓存压缩包成员

# draft
search_pool_setting_archive_cache_description = 将扫描过的压缩包图片列表和目录水位持久化到 search_pools.sqlite，加速 query: 标签搜索。

# draft
search_pool_setting_inner_page_discovery = 按内页发现未标记压缩包

# draft
search_pool_setting_inner_page_discovery_description = 在 query: 标签搜索中，即使外层压缩包本身没有匹配标签，也列出缓存里内页命中的压缩包。

# draft
search_pool_setting_matched_covers = 使用命中页作为临时封面

# draft
search_pool_setting_matched_covers_description = 在 query: 标签搜索命中压缩包内页时，提取首个命中页作为临时缩略图封面。

# draft
search_pool_setting_resume_prompt = 提示恢复上次打开的文件

# draft
search_pool_setting_resume_prompt_description = 重新打开搜索预设或查询时，显示轻提示以便跳转回上次打开的文件。

# draft
search_pool_toggle_title = 切换增量搜索池功能

# draft
search_pool_toggle_description = 切换增量搜索预设池的某一项功能开关。
query_edit_folds = 编辑折叠组
query_remove_bucket = 移除上级目录大组{ $name }
query_remove_folder_fold = 移除文件夹折叠{ $name }
query_remove_label_fold = 移除分组折叠{ $name }
query_clear_folds = 清除所有已保存分组
query_fold_incompatible = 分组方式不同。请先清除已保存的分组，再更改分组方式。
search_pool_open_folded = 打开含折叠组的增量搜索预设
search_pool_open_folded_description = 打开增量搜索预设时恢复已保存的分组
search_pool_edit_folds = 编辑增量搜索预设的折叠组
search_pool_edit_folds_description = 修改折叠组并保留搜索索引
search_pool_folds_saved = 已更新折叠组
search_pool_folds_failed = 无法保存折叠组，{ $error }

search_pool_pin_hits = 命中页置顶高亮
search_pool_pin_hits_tip = 在压缩包预览中优先显示命中页，用星标标出原始页码
search_pool_matched_only = 仅向 Reader 发送命中页
search_pool_matched_only_tip = 搜索结果中的压缩包有命中页时，阅读器只打开这些页
