impl DiskApp {
    fn current_location(&self, cx: &App) -> ViewLocation {
        ViewLocation {
            scope: self.scope,
            map_root: self.map_root,
            selected: self.selected,
            expanded: self.expanded.clone(),
            mode: self.mode,
            query: self.search.read(cx).value().to_string(),
            exclude: self.exclude.read(cx).value().to_string(),
            minimum: self.minimum.read(cx).value().to_string(),
            extension: self.extension.clone(),
            duplicates: self.duplicates,
            scroll: self
                .table
                .read(cx)
                .vertical_scroll_handle
                .0
                .borrow()
                .base_handle
                .offset(),
        }
    }
    fn apply_location(
        &mut self,
        location: ViewLocation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.scope = location.scope;
        self.map_root = location.map_root;
        self.selected = location.selected;
        self.expanded = location.expanded;
        if let Some(data) = &self.data {
            self.expanded.retain(|&id| data.snapshot.contains_node(id));
        }
        self.mode = location.mode;
        self.extension = location.extension;
        self.duplicates = location.duplicates;
        for (input, value) in [
            (&self.search, location.query),
            (&self.exclude, location.exclude),
            (&self.minimum, location.minimum),
        ] {
            input.update(cx, |state, cx| state.set_value(value, window, cx));
        }
        self.pending_scroll = Some(location.scroll);
        self.locate_pending = false;
        self.request_query(cx);
        self.request_map(cx);
    }
    fn navigate_to(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .data
            .as_ref()
            .and_then(|data| data.snapshot.nodes.get(id))
            .is_none_or(|node| !node.is_dir)
        {
            return;
        }
        if id == self.scope {
            self.select(id, cx);
            self.map_root = id;
            self.request_map(cx);
            return;
        }
        let current = self.current_location(cx);
        let mut next = current.clone();
        next.scope = id;
        next.map_root = id;
        next.selected = id;
        next.expanded.insert(id);
        next.mode = Mode::Tree;
        next.query.clear();
        next.exclude.clear();
        next.minimum.clear();
        next.extension = None;
        next.duplicates = false;
        next.scroll = point(px(0.), px(0.));
        self.history.push(current, next.clone());
        self.apply_location(next, window, cx);
    }
    fn go_back(&mut self, _: &GoBack, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(location) = self.history.back(self.current_location(cx)) {
            self.apply_location(location, window, cx);
        }
    }
    fn go_forward(&mut self, _: &GoForward, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(location) = self.history.forward(self.current_location(cx)) {
            self.apply_location(location, window, cx);
        }
    }
    fn edit_location(&mut self, _: &EditLocation, window: &mut Window, cx: &mut Context<Self>) {
        if self.cleanup_busy || self.job.is_some() || self.elevation_pending() {
            return;
        }
        self.path_editing = true;
        self.path.update(cx, |state, cx| state.focus(window, cx));
        cx.notify();
    }
    fn select_map_node(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        if !self
            .data
            .as_ref()
            .is_some_and(|data| data.snapshot.contains_node(id))
        {
            return;
        }
        window.focus(&self.map_focus, cx);
        self.select(id, cx);
        self.sidebar_tab = SidebarTab::Details;
        self.show_types = true;
        // Reveal in the current tree without changing scope, filters or map root.
        if self.mode == Mode::Tree && !self.is_filtered(cx) {
            if let Some(data) = &self.data {
                let mut current = id;
                while let Some(parent) = data.snapshot.nodes[current].parent {
                    self.expanded.insert(parent);
                    current = parent;
                }
            }
            self.locate_pending = true;
            self.request_query(cx);
        }
    }
    pub fn toggle_mark(&mut self, id: usize, cx: &mut Context<Self>) {
        if self.cleanup_busy || self.job.is_some() || self.elevation_pending() || id == 0 {
            return;
        }
        let Some(data) = &self.data else {
            return;
        };
        if !data.snapshot.contains_node(id) {
            return;
        }
        if !self.marked.remove(&id) {
            self.marked.insert(id);
        }
        self.mark_plan = Arc::new(interaction::mark_plan(&data.snapshot, &self.marked));
        self.update_table(cx);
    }
    fn marking_key(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if (event.keystroke.key == "space" || event.keystroke.key == " ")
            && !event.keystroke.modifiers.control
            && !event.keystroke.modifiers.platform
            && !event.keystroke.modifiers.alt
        {
            cx.stop_propagation();
            if !event.is_held {
                self.toggle_mark(self.selected, cx);
            }
        }
    }
    fn mark_selected(&mut self, _: &ToggleMark, _: &mut Window, cx: &mut Context<Self>) {
        self.toggle_mark(self.selected, cx);
    }
    fn review_marks(&mut self, _: &ReviewMarks, _: &mut Window, cx: &mut Context<Self>) {
        self.sidebar_tab = SidebarTab::Review;
        self.show_types = true;
        cx.notify();
    }
    fn confirm_trash(&mut self, ids: Vec<usize>, window: &mut Window, cx: &mut Context<Self>) {
        if self.cleanup_busy
            || self.job.is_some()
            || self.load_rx.is_some()
            || self.elevation_pending()
        {
            return;
        }
        let Some(data) = &self.data else {
            return;
        };
        let snapshot = data.snapshot.clone();
        let plan = interaction::mark_plan(&snapshot, &ids.into_iter().collect());
        if plan.roots.is_empty() {
            self.status = "扫描根目录不能移到回收站，请选择具体文件或子目录".into();
            cx.notify();
            return;
        }
        let paths = plan
            .roots
            .iter()
            .map(|&id| pretty_path(&snapshot.path(id)))
            .collect::<Vec<_>>()
            .join("\n");
        let detail = format!(
            "所选项目占用合计 {}，实际释放空间可能受硬链接等影响。\n\n{}",
            bytes(plan.allocated),
            paths
        );
        let title = format!("将 {} 个项目移到系统回收站？", plan.roots.len());
        let owner = cx.weak_entity();
        self.cleanup_busy = true;
        // Keep confirmation in the owning GPUI window. Native macOS sheets can
        // survive programmatic parent removal and prevent NSApplication quitting.
        window.open_alert_dialog(cx, move |alert, _, _| {
            let confirm_owner = owner.clone();
            let close_owner = owner.clone();
            let snapshot = snapshot.clone();
            let plan = plan.clone();
            alert
                .title(title.clone())
                .description(
                    div()
                        .id("cleanup-confirmation-details")
                        .max_h(px(280.))
                        .overflow_y_scroll()
                        .child(detail.clone()),
                )
                .width(px(520.))
                .confirm()
                .cancel_text("取消")
                .ok_text("移到回收站")
                .ok_variant(ButtonVariant::Danger)
                .on_ok(move |_, _, cx| {
                    let _ = confirm_owner.update(cx, |app, cx| {
                        app.begin_cleanup(snapshot.clone(), plan.clone(), cx);
                    });
                    true
                })
                .on_close(move |_, _, cx| {
                    let _ = close_owner.update(cx, |app, cx| {
                        if app.cleanup_rx.is_none() {
                            app.cleanup_busy = false;
                        }
                        cx.notify();
                    });
                })
        });
        cx.notify();
    }
    fn begin_cleanup(&mut self, snapshot: Arc<Snapshot>, plan: MarkPlan, cx: &mut Context<Self>) {
        if self.cleanup_rx.is_some() {
            return;
        }
        if !self
            .data
            .as_ref()
            .is_some_and(|data| Arc::ptr_eq(&data.snapshot, &snapshot))
        {
            self.cleanup_busy = false;
            self.status = "扫描结果已更新，请重新选择项目".into();
            cx.notify();
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.cleanup_rx = Some(rx);
        self.status = "正在移到系统回收站…".into();
        std::thread::spawn(move || {
            let mut report = CleanupReport {
                snapshot: snapshot.clone(),
                succeeded: vec![],
                failed: vec![],
            };
            for id in plan.roots {
                let result = interaction::trash_target(&snapshot, id).and_then(|path| {
                    trash::delete(path).map_err(|error| std::io::Error::other(error.to_string()))
                });
                match result {
                    Ok(()) => report.succeeded.push(id),
                    Err(error) => report.failed.push((id, error.to_string())),
                };
            }
            let _ = tx.send(report);
        });
        cx.notify();
    }
    fn poll_cleanup(&mut self, cx: &mut Context<Self>) {
        if let Some(rx) = &self.cleanup_rx {
            let report = match rx.try_recv() {
                Ok(report) => report,
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.cleanup_busy = false;
                    self.cleanup_rx = None;
                    self.status = "回收站操作线程已停止，请重新扫描".into();
                    cx.notify();
                    return;
                }
            };
            self.cleanup_rx = None;
            self.status = format!(
                "已移到回收站 {} 项，失败 {} 项",
                report.succeeded.len(),
                report.failed.len()
            );
            if let Some((id, error)) = report.failed.first() {
                self.status.push_str(&format!(
                    " · {}：{}",
                    pretty_path(&report.snapshot.path(*id)),
                    error
                ));
            }
            if self
                .data
                .as_ref()
                .is_some_and(|data| Arc::ptr_eq(&data.snapshot, &report.snapshot))
            {
                self.pending_removals = report.succeeded;
            }
            self.cleanup_busy = !self.pending_removals.is_empty();
            cx.notify();
        }
        if !self.pending_removals.is_empty() {
            self.apply_removals(cx);
        }
    }

    fn apply_removals(&mut self, cx: &mut Context<Self>) {
        // Release the view references, then wait for any in-flight readers
        // (including exports) on the next poll instead of copying the arena.
        let data = self.data.as_mut().unwrap();
        self.pending_query = None;
        self.pending_map = None;
        self.table.update(cx, |table, _| {
            table.delegate_mut().snapshot = None;
            table.delegate_mut().index = None;
        });
        self.types
            .update(cx, |types, _| types.delegate_mut().index = None);
        let (Some(snapshot), Some(index)) = (
            Arc::get_mut(&mut data.snapshot),
            Arc::get_mut(&mut data.index),
        ) else {
            self.table.update(cx, |table, _| {
                table.delegate_mut().snapshot = Some(data.snapshot.clone());
                table.delegate_mut().index = Some(data.index.clone());
            });
            self.types.update(cx, |types, _| {
                types.delegate_mut().index = Some(data.index.clone())
            });
            return;
        };

        let removed = self.pending_removals.iter().copied().collect();
        let fallback = |id| interaction::surviving_ancestor(snapshot, &removed, id);
        self.scope = fallback(self.scope);
        self.selected = fallback(self.selected);
        self.map_root = fallback(self.map_root);
        for location in self.history.entries_mut() {
            location.scope = fallback(location.scope);
            location.selected = fallback(location.selected);
            location.map_root = fallback(location.map_root);
        }
        index.remove_subtrees(snapshot, &self.pending_removals);
        self.pending_removals.clear();
        self.cleanup_busy = false;
        self.expanded.retain(|&id| snapshot.contains_node(id));
        self.marked.retain(|&id| snapshot.contains_node(id));
        self.mark_plan = Arc::new(interaction::mark_plan(snapshot, &self.marked));

        // Never expose a deleted row or tile while the new sort/filter and
        // layout are being computed. New versions discard stale worker results.
        self.table.update(cx, |table, cx| {
            table.delegate_mut().rows = Arc::default();
            table.clear_selection(cx);
        });
        // Surviving file rows keep their sort keys and filters. Only requery
        // when results may need refilling, regrouping or reordering.
        let requery = self.querying
            || match self.mode {
                Mode::Files => {
                    self.duplicates
                        || self.include_folders
                        || (self.limit > 0 && self.rows.len() >= self.limit)
                }
                Mode::Tree => true,
            };
        Arc::make_mut(&mut self.rows).retain(|row| snapshot.contains_node(row.id));
        self.tiles
            .retain(|tile| tile.id.is_none_or(|id| snapshot.contains_node(id)));
        self.types.update(cx, |types, cx| {
            types.delegate_mut().set_index(data.index.clone());
            types.clear_selection(cx);
            types.refresh(cx);
            cx.notify();
        });
        self.update_table(cx);
        if requery {
            self.request_query(cx);
        }
        self.request_map(cx);
    }
}
