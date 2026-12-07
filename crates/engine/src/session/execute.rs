use serde_json::json;

use super::{Arc, EngineError, Result, Session, Snapshot, Value, cmd, find_command};

/// Maximum number of commands accepted in a single batch call.
pub const MAX_BATCH_COMMANDS: usize = 10_000;

impl Session {
    // ---------------- programmatic execution ----------------

    /// Parse `{commands: [{command, params?}], stop_on_error?}` for batch execution.
    pub fn parse_batch_request(p: &Value) -> std::result::Result<(Vec<(String, Value)>, bool), String> {
        let Some(items) = p.get("commands").and_then(Value::as_array) else {
            return Err("missing `commands` array".into());
        };
        if items.len() > MAX_BATCH_COMMANDS {
            return Err(format!("too many commands in batch: {} (max {MAX_BATCH_COMMANDS})", items.len()));
        }
        let stop_on_error = p.get("stop_on_error").or_else(|| p.get("stopOnError")).and_then(Value::as_bool).unwrap_or(true);
        let mut out = Vec::with_capacity(items.len());
        for (idx, item) in items.iter().enumerate() {
            let Some(obj) = item.as_object() else {
                return Err(format!("batch item {idx} must be an object"));
            };
            let Some(cmd) = obj.get("command").or_else(|| obj.get("id")).and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                return Err(format!("batch item {idx} is missing `command`"));
            };
            let params = match obj.get("params") {
                None | Some(Value::Null) => json!({}),
                Some(v) if v.is_object() => v.clone(),
                Some(_) => return Err(format!("batch item {idx} (`{cmd}`): `params` must be an object")),
            };
            out.push((cmd.to_string(), params));
        }
        Ok((out, stop_on_error))
    }

    /// Open a temporary undo group on the active document for a batch if no group is open.
    pub fn begin_batch_undo(&mut self) -> Option<(u64, usize)> {
        let st = self.state_mut().ok()?;
        if st.undo_ctl.group.is_some() {
            return None;
        }
        let uid = st.uid;
        st.begin_undo_group();
        let start = st.undo_ctl.group?;
        Some((uid, start))
    }

    /// Drop intermediate undo snapshots captured inside an active batch group so large batches
    /// keep O(1) undo memory and never evict the pre-batch snapshot at `MAX_UNDO`.
    pub fn compact_batch_undo(&mut self, guard: Option<(u64, usize)>) {
        let Some((uid, start)) = guard else { return };
        if let Some(st) = self.docs.iter_mut().find(|d| d.uid == uid)
            && st.undo_ctl.group == Some(start)
            && st.undo.len() > start + 1
        {
            st.undo.truncate(start + 1);
        }
    }

    /// Close the undo group opened by [`Session::begin_batch_undo`], collapsing the batch into one
    /// undo step.
    pub fn end_batch_undo(&mut self, guard: Option<(u64, usize)>) {
        let Some((uid, _)) = guard else { return };
        if let Some(st) = self.docs.iter_mut().find(|d| d.uid == uid) {
            st.end_undo_group();
        }
    }

    /// Format the batch response JSON (`{executed, results}` on full success, adding `failed` and
    /// `errors` when `stop_on_error` is false and errors occurred).
    pub fn format_batch_result(executed: usize, results: Vec<Value>, errors: Vec<Value>) -> Value {
        if errors.is_empty() {
            json!({ "executed": executed, "results": results })
        } else {
            json!({ "executed": executed, "failed": errors.len(), "results": results, "errors": errors })
        }
    }

    /// Execute a batch of JSON commands inside one undo group.
    pub fn execute_batch(&mut self, p: &Value) -> std::result::Result<Value, String> {
        let (commands, stop_on_error) = Self::parse_batch_request(p)?;
        let guard = self.begin_batch_undo();
        let mut results = Vec::with_capacity(commands.len());
        let mut errors = Vec::new();
        let mut executed = 0usize;
        for (idx, (cmd, params)) in commands.into_iter().enumerate() {
            match self.execute(&cmd, &params) {
                Ok(v) => {
                    executed += 1;
                    results.push(v);
                    self.compact_batch_undo(guard);
                }
                Err(e) => {
                    let msg = e.to_string();
                    if stop_on_error {
                        self.end_batch_undo(guard);
                        return Err(format!("batch failed at index {idx} (`{cmd}`): {msg} (executed {executed})"));
                    }
                    let err_obj = json!({ "index": idx, "command": cmd, "error": msg });
                    errors.push(err_obj.clone());
                    results.push(err_obj);
                }
            }
        }
        self.end_batch_undo(guard);
        Ok(Self::format_batch_result(executed, results, errors))
    }

    /// Run a command with JSON parameters (no dialogs). Records undo when the drawing changes.
    ///
    /// The command itself is guarded below, where its own panic can be told apart. This guard is
    /// for everything around it: the passes after a command (constraints, associativity, groups)
    /// are as able to panic as the command, and a panic there restores the drawing the same way.
    pub fn execute(&mut self, id: &str, params: &Value) -> Result<Value> {
        let before = self.state().ok().map(|s| (s.doc.clone(), s.selection.clone(), s.uid));
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.execute_guarded(id, params))) {
            Ok(r) => r,
            Err(p) => {
                if let Some((doc, sel, uid)) = before
                    && let Some(st) = self.docs.iter_mut().find(|d| d.uid == uid)
                {
                    st.restore_drawing(doc);
                    st.selection = sel;
                }
                Err(EngineError::Internal(id.into(), crate::guard::message(&*p)))
            }
        }
    }

    /// Run a command by id, unless the automation roots, its own state or the block editor refuse it.
    fn execute_guarded(&mut self, id: &str, params: &Value) -> Result<Value> {
        let spec = find_command(id).ok_or_else(|| EngineError::UnknownCommand(id.to_string()))?;
        if let Some(why) = crate::file_access::commands::refusal(spec.id) {
            return Err(EngineError::Disabled(spec.id.into(), why));
        }
        (spec.enabled)(self).map_err(|m| EngineError::Disabled(spec.id.into(), m))?;
        if let Some(why) = cmd::blocks::bedit::refused_in_editor(self, spec.id) {
            return Err(EngineError::Disabled(spec.id.into(), why));
        }
        let before = self.state().ok().map(|s| (s.doc.clone(), s.selection.clone(), s.uid));
        let editing = self.state().is_ok_and(|s| s.block_edit.is_some());
        let run = spec.run;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(self, params)));
        let result = match result {
            Ok(r) => r,
            Err(p) => {
                let msg = p
                    .downcast_ref::<&str>()
                    .map(ToString::to_string)
                    .or_else(|| p.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "panic".into());
                // Restore the drawing as it was.
                if let Some((doc, sel, uid)) = &before
                    && let Some(st) = self.docs.iter_mut().find(|d| d.uid == *uid)
                {
                    st.restore_drawing(doc.clone());
                    st.selection = sel.clone();
                }
                return Err(EngineError::Internal(id.into(), msg));
            }
        };
        let violation = before.as_ref().and_then(|b| cmd::blocks::refedit::after_command(self, &b.0, spec.id));
        let result = match (violation, result) {
            (Some(m), Ok(_)) => Err(EngineError::Other(m)),
            (_, r) => r,
        };
        // Opening or closing the Block Editor swaps the whole drawing: nothing in it changed.
        if self.state().is_ok_and(|s| s.block_edit.is_some()) == editing {
            self.after_command(before.as_ref().map(|b| &b.0), before.as_ref().map(|b| b.2), spec.undoable && result.is_ok());
        }
        let result = match (result, &before) {
            (Ok(v), Some((doc, sel, uid))) if spec.undoable => self.refuse_non_finite(Some(*uid), doc, sel, spec.id).map(|()| v),
            (r, _) => r,
        };
        let grouped = self.lisp_groups_undo();
        let mut in_routine = None;
        if spec.undoable
            && let Some((doc, sel, uid)) = before
            && let Some(st) = self.docs.iter_mut().find(|d| d.uid == uid)
            && !Arc::ptr_eq(&doc, &st.doc)
        {
            let snap = Snapshot { label: spec.label.to_string(), doc, selection: sel };
            // Inside a LISP routine the routine's single undo step records it, and the routine
            // keeps it for U inside it.
            if grouped {
                in_routine = Some(snap);
            } else {
                st.push_undo(snap);
            }
            st.revision += 1;
        }
        if let Some(snap) = in_routine {
            self.lisp_record_step(snap);
        }
        result
    }

    /// Bump the revision without an undo step (view-only or settings changes that redraw).
    pub fn touch(&mut self) {
        if let Ok(st) = self.state_mut() {
            st.revision += 1;
        }
    }

    // ---------------- undo ----------------

    /// Take the last step back. Inside a LISP routine, the routine's last command first; past
    /// those, the drawing's step before the routine, which then starts from there.
    pub fn undo(&mut self) -> Result<Option<String>> {
        // A REFCLOSE Save that wrote an xref's file stops U inside a routine as it does outside.
        if let Some(why) = self.lisp_undo_barrier() {
            return Err(EngineError::Other(why));
        }
        if let Some(label) = self.lisp_take_back(false) {
            return Ok(Some(label));
        }
        let st = self.state_mut()?;
        if let Some(why) = st.undo.last().and_then(|snap| cmd::blocks::refedit::undo_barrier(&st.doc, &snap.doc)) {
            return Err(EngineError::Other(why));
        }
        let Some(snap) = st.undo.pop() else { return Ok(None) };
        let cur = st.swap_in(snap);
        let label = cur.label.clone();
        st.redo.push(cur);
        self.lisp_rebase();
        Ok(Some(label))
    }

    /// Bring back what the last undo took back; inside a LISP routine, what U inside it took first.
    pub fn redo(&mut self) -> Result<Option<String>> {
        if let Some(label) = self.lisp_take_back(true) {
            return Ok(Some(label));
        }
        let st = self.state_mut()?;
        let Some(snap) = st.redo.pop() else { return Ok(None) };
        let cur = st.swap_in(snap);
        let label = cur.label.clone();
        st.undo.push(cur);
        self.lisp_rebase();
        Ok(Some(label))
    }
}
