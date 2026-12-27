use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};
use meshdesk_transport::config::{MAX_SAVED_DEVICES, SavedDevice, save_app_config};

use super::{ConsoleState, DeviceDraft, SaveOutcome};

impl ConsoleState {
    pub fn touch_device_connected(&mut self, target: &str) -> Option<String> {
        let now = now_unix_secs();
        if let Some(dev) = self.devices.iter_mut().find(|d| d.peer_id == target) {
            dev.last_connected_unix = now;
            let cfg = self.collect_config();
            if let Ok(rendered) = save_app_config(&self.config_path, &cfg) {
                self.saved_cfg = cfg;
                return Some(rendered);
            }
        }
        None
    }

    pub fn upsert_device(
        &mut self,
        editing_idx: Option<usize>,
        input: DeviceDraft,
    ) -> Result<(String, SaveOutcome)> {
        let name = input.name.trim().to_string();
        let peer_id = input.peer_id.trim().to_string();
        let group = {
            let g = input.group.trim();
            if g.is_empty() {
                "默认".to_string()
            } else {
                g.to_string()
            }
        };
        let note = input.note.trim().to_string();

        if name.is_empty() || peer_id.is_empty() {
            bail!("请填写设备别名与远端节点 ID");
        }

        if let Some(idx) = editing_idx {
            if let Some(d) = self.devices.get_mut(idx) {
                d.name = name.clone();
                d.peer_id = peer_id;
                d.group = group;
                d.note = note;
                d.pinned = input.pinned;
            }
        } else if let Some(existing) = self.devices.iter_mut().find(|d| d.peer_id == peer_id) {
            existing.name = name.clone();
            existing.group = group;
            existing.note = note;
            existing.pinned = input.pinned;
        } else {
            if self.devices.len() >= MAX_SAVED_DEVICES {
                bail!("设备簿已达到上限（{MAX_SAVED_DEVICES} 台），请先清理旧设备");
            }
            self.devices.push(SavedDevice {
                name: name.clone(),
                peer_id,
                group,
                note,
                pinned: input.pinned,
                last_connected_unix: 0,
            });
        }

        let outcome = self.save()?;
        Ok((name, outcome))
    }

    pub fn toggle_device_pin(&mut self, idx: usize) -> Result<Option<SaveOutcome>> {
        let Some(dev) = self.devices.get_mut(idx) else {
            return Ok(None);
        };
        dev.pinned = !dev.pinned;
        let outcome = self.save()?;
        Ok(Some(outcome))
    }

    pub fn delete_device(&mut self, idx: usize) -> Result<Option<(String, SaveOutcome)>> {
        if idx >= self.devices.len() {
            return Ok(None);
        }
        let removed = self.devices.remove(idx);
        let outcome = self.save()?;
        Ok(Some((removed.name, outcome)))
    }

    pub fn device_groups(&self) -> Vec<String> {
        let mut groups: Vec<String> = vec!["全部".to_string(), "★ 置顶".to_string()];
        for d in &self.devices {
            if !d.group.is_empty() && !groups.iter().any(|g| g == &d.group) {
                groups.push(d.group.clone());
            }
        }
        groups
    }

    pub fn visible_device_indices(&self, group_filter: &str, keyword: &str) -> Vec<usize> {
        let kw = keyword.trim().to_ascii_lowercase();
        let mut indices: Vec<usize> = self
            .devices
            .iter()
            .enumerate()
            .filter(|(_, d)| {
                let group_ok = match group_filter {
                    "全部" => true,
                    "★ 置顶" => d.pinned,
                    other => d.group == other,
                };
                let kw_ok = kw.is_empty()
                    || d.name.to_ascii_lowercase().contains(&kw)
                    || d.peer_id.to_ascii_lowercase().contains(&kw)
                    || d.group.to_ascii_lowercase().contains(&kw)
                    || d.note.to_ascii_lowercase().contains(&kw);
                group_ok && kw_ok
            })
            .map(|(i, _)| i)
            .collect();

        indices.sort_by(|&a, &b| {
            let da = &self.devices[a];
            let db = &self.devices[b];
            db.pinned
                .cmp(&da.pinned)
                .then_with(|| db.last_connected_unix.cmp(&da.last_connected_unix))
                .then_with(|| da.name.cmp(&db.name))
        });
        indices
    }

    pub fn top_device_indices(&self, limit: usize) -> Vec<usize> {
        let mut indices: Vec<usize> = (0..self.devices.len()).collect();
        indices.sort_by(|&a, &b| {
            let da = &self.devices[a];
            let db = &self.devices[b];
            db.pinned
                .cmp(&da.pinned)
                .then_with(|| db.last_connected_unix.cmp(&da.last_connected_unix))
        });
        indices.truncate(limit);
        indices
    }

    pub fn add_allow_peers_raw(&mut self, raw: &str) -> usize {
        let mut added = 0;
        for item in raw
            .trim()
            .split(|c: char| c.is_whitespace() || c == ',' || c == ';')
        {
            let s = item.trim();
            if !s.is_empty() && !self.allow_peers.iter().any(|p| p == s) {
                self.allow_peers.push(s.to_string());
                self.dirty = true;
                added += 1;
            }
        }
        added
    }

    pub fn add_allow_peer_and_save(&mut self, peer: String) -> Result<Option<SaveOutcome>> {
        let trimmed = peer.trim();
        if trimmed.is_empty() || self.allow_peers.iter().any(|x| x == trimmed) {
            return Ok(None);
        }
        self.allow_peers.push(trimmed.to_string());
        let outcome = self.save()?;
        Ok(Some(outcome))
    }

    pub fn remove_allow_peer(&mut self, idx: usize) -> bool {
        if idx < self.allow_peers.len() {
            self.allow_peers.remove(idx);
            self.dirty = true;
            true
        } else {
            false
        }
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
