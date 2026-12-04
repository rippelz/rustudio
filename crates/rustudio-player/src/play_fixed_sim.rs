//! Play under fixed simulation (Workspace.UseFixedSimulation, and every
//! AuthorityMode Server place: rustudio_core::authority, fixed_sim.rs).
//!
//! Each rendered frame runs `k` whole 1/60 s simulation frames
//! (`FixedSim::advance`, at most 4). Studio 0.749's order (measured), on
//! Play's split frame (the world's last step runs as a job and its frame
//! ends at the next display boundary, play.rs `step_play`):
//!
//! - k ≥ 1: PreAnimation(k/60), Stepped, PreSimulation(k/60); then for
//!   each simulation frame f: the BindToAnimation callbacks (server, then
//!   client), the Animators (1/60), stepHumanoid (`hum_pre(1/60)`) and the
//!   other Humanoids, the BindToSimulation callbacks (server, then
//!   client), the pose, and exactly four 240 Hz world ticks (inline for all
//!   but the last frame, which runs as today's job); after the join
//!   PostSimulation(k/60) and Heartbeat(the rendered frame).
//! - k = 0: no PreAnimation, PreSimulation, world step or PostSimulation:
//!   Heartbeat, the scripts' step and replication only (and the client's
//!   RenderStepped / PreRender).
//!
//! Classic places never come here.

use super::*;
use rustudio_engine::runtime::BindKind;

impl Game {
    /// The simulation part of a rendered frame under fixed simulation, from
    /// where `step_play` would start the world's step. `k` frames are due;
    /// `first` is the number of the first of them.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn step_fixed_frames(
        &mut self,
        host: &mut dyn GameHost,
        keyboard: &PlayKeyboard,
        display_keys: &mut Option<PlayKeys>,
        mode: RunMode,
        dt: f32,
        realtime: bool,
        k: u32,
        first: u64,
    ) {
        if k == 0 {
            // Nothing simulated: Heartbeat, scripts and replication only.
            let input = PlayFrameInput {
                mode, dt, realtime, humanoid: None, local_input_edge: self.play_input_pose_due,
                sim_frames: Some(0), earlier: StepResult::default(),
            };
            let keys = display_keys.get_or_insert_with(|| self.capture_play_keys(keyboard));
            self.finish_play_tick(host, input, StepResult::default(), keys);
            return;
        }
        let step = 1.0 / rustudio_core::mech::SIM_HZ as f32;
        let sim_dt = k as f32 * step;
        {
            let _s = rustudio_core::bench::scope("p2a_lua_pre");
            if mode == RunMode::Play && !studio_path() {
                self.hum_face_camera();
            }
            // PreAnimation, then Stepped and PreSimulation, once per rendered
            // frame with the frames' time (measured in Studio 0.749); the Animators step per
            // simulation frame below.
            self.lua_pre_physics(mode, sim_dt, 0);
            self.lua_pre_physics(mode, sim_dt, 1);
        }
        let mut earlier = StepResult::default();
        let mut carried: Option<hum_glue::HumFrameOut> = None;
        let server_authority = self.play.as_ref().is_some_and(|s| s.authority.server) && mode == RunMode::Play;
        for i in 0..k {
            let frame = first + u64::from(i);
            let last = i + 1 == k;
            if server_authority {
                let _s = rustudio_core::bench::scope("p2_input_stream");
                self.copy_inputs(frame);
            }
            {
                let _s = rustudio_core::bench::scope("p2_sim_binds");
                self.sim_binds_both(mode, BindKind::Animation, frame);
                if server_authority {
                    self.take_server_jumps();
                }
                self.step_animators(mode, step);
            }
            let sc = rustudio_core::bench::scope("p2_character");
            let mut hum_out: Option<hum_glue::HumFrameOut> = None;
            if mode == RunMode::Play && self.play_has_character()
                && !self.play.as_ref().is_some_and(|s| s.map.gameplay_paused())
            {
                let _s = rustudio_core::bench::scope("p2_player_humanoid");
                hum_out = Some(self.hum_pre(step));
            }
            {
                let _s = rustudio_core::bench::scope("p2_npc_pre");
                self.npc_pre(step);
            }
            {
                let _s = rustudio_core::bench::scope("p2_sim_binds");
                self.sim_binds_both(mode, BindKind::Simulation, frame);
            }
            if hum_out.is_some() {
                let _s = rustudio_core::bench::scope("p2_client_writes");
                if let Some(model) = self.play.as_ref().and_then(|s| s.character.as_ref()).map(|c| c.model) {
                    self.hum_client_writes(model);
                }
            }
            if hum_out.is_some() {
                self.hum_sim_root_writes();
            }
            self.sim_frame_sync();
            if hum_out.is_some() {
                self.hum_roots_seen();
                let _pose = rustudio_core::bench::scope("p2_humanoid_pose");
                self.hum_pose();
            }
            {
                let _pose = rustudio_core::bench::scope("p2_npc_pose");
                self.npc_pose();
                self.server_pose_rigs();
            }
            drop(sc);
            self.sync_touch_interest();
            if !last {
                // An earlier simulation frame: its world ticks now, on this
                // thread, and its poses published for the next frame's
                // callbacks to read.
                let _sc = rustudio_core::bench::scope("p3_physics_step");
                let result = {
                    let s = self.play.as_mut().expect("playing");
                    s.physics.set_realtime(realtime);
                    s.physics.step(&mut self.doc, step)
                };
                self.set_both_sim_frames(frame + 1);
                self.npc_post();
                self.server_pose_rigs();
                if let Some(mut o) = hum_out {
                    self.hum_post(&mut o);
                    if let Some(c) = carried.take() {
                        o.absorb_earlier(c);
                    }
                    carried = Some(o);
                }
                earlier.moved.extend(result.moved);
                earlier.touches.extend(result.touches);
                earlier.fallen.extend(result.fallen);
                continue;
            }
            // The last one: today's job (or inline), finished at the next
            // display boundary (`finish_play_tick`).
            if let (Some(o), Some(c)) = (hum_out.as_mut(), carried.take()) {
                o.absorb_earlier(c);
            }
            let sc = rustudio_core::bench::scope("p3_physics_step");
            let input = PlayFrameInput {
                mode, dt, realtime, humanoid: hum_out, local_input_edge: self.play_input_pose_due,
                sim_frames: Some(k), earlier: std::mem::take(&mut earlier),
            };
            let s = self.play.as_mut().expect("playing");
            let mut physics = s.physics.0.take().expect("physics is ready");
            physics.set_realtime(realtime);
            let queued = if realtime {
                let skip = physics.skip.clone();
                physics.start_frame(&mut self.doc, step).map(|job| (job, skip))
            } else {
                Err(physics)
            };
            match queued {
                Ok((job, skip)) => {
                    s.pending_frame = Some(PendingPlayFrame {
                        input, job: Some(job), ready: None, deferred_dt: 0.0, skip,
                    });
                    self.set_both_sim_frames(frame + 1);
                    self.shown_front();
                }
                Err(mut physics) => {
                    let result = physics.step(&mut self.doc, step);
                    s.physics.0 = Some(physics);
                    drop(sc);
                    self.set_both_sim_frames(frame + 1);
                    let keys = display_keys.get_or_insert_with(|| self.capture_play_keys(keyboard));
                    self.finish_play_tick(host, input, result, keys);
                }
            }
        }
    }

    /// Server Authority: the client's inputs, ControlStates and camera reach
    /// the server's copies before this simulation frame's callbacks
    /// (input_stream.rs), and the client learns which character it
    /// predicts (prediction.rs).
    fn copy_inputs(&mut self, frame: u64) {
        let input = self.with_side(Side::Client, |rt, _, _| {
            rustudio_engine::input_stream::collect_client(&rt.lua, frame).map_err(|e| {
                if let Some(mut w) = rt.world_mut() {
                    w.output.push((Level::Warn, format!("Server Authority input: {}", rustudio_engine::runtime::describe_error(&e))));
                }
            })
        });
        let Some(Ok(input)) = input else { return };
        let Some(s) = self.play.as_mut() else { return };
        let player = s.player;
        let hrp = s.character.as_ref().and_then(|c| s.map.s2c.get(&c.rig.root).copied());
        if let Some(w) = s.client.as_mut().and_then(|c| c.world.as_mut()) {
            if w.predicted.character.map(|c| c.0) != hrp {
                let now = w.time;
                w.predicted.character = hrp.map(|h| (h, now));
            }
        }
        self.with_side(Side::Server, |rt, _, map| {
            if let Err(e) = rustudio_engine::input_stream::apply_server(&rt.lua, &input, &map.c2s, player) {
                if let Some(mut w) = rt.world_mut() {
                    w.output.push((Level::Warn, format!("Server Authority input: {}", rustudio_engine::runtime::describe_error(&e))));
                }
            }
            rt.dispatch();
        });
    }

    /// Server Authority: both sides' instances made in simulation callbacks
    /// since the last replication, keyed for stitching (stitch.rs).
    pub(super) fn gather_stitch_keys(&mut self) {
        let Some(s) = self.play.as_mut() else { return };
        let take = |side: Option<&mut SideState>| {
            side.and_then(|x| x.world.as_mut()).map(|w| std::mem::take(&mut w.stitch.made)).unwrap_or_default()
        };
        let server = take(s.server.as_mut());
        let client = take(s.client.as_mut());
        if !server.is_empty() || !client.is_empty() {
            s.map.add_stitch_keys(server, client);
        }
    }

    /// Server Authority: client-made instances the server never made go once
    /// the server's state for their frame has arrived (Studio 0.749).
    pub(super) fn remove_unmatched_stitches(&mut self) {
        let gone = match self.play.as_mut() {
            Some(s) => s.map.unmatched_stitches(),
            None => return,
        };
        if gone.is_empty() {
            return;
        }
        // (Only ones in the DataModel: one never parented stays as it is, as in Studio;
        // an Animate keeps its Animation objects unparented in a table.)
        self.with_side(Side::Client, |rt, _, _| {
            for c in gone {
                let placed = rt.world_mut().is_some_and(|w| {
                    let d = w.d();
                    d.is_ancestor(d.dom.root_ref(), c)
                });
                if placed {
                    rt.apply_destroy(c);
                }
            }
            rt.dispatch();
        });
    }

    /// Server Authority: a jump the server's PlayerModule asked for in this
    /// frame's BindToAnimation callbacks (Humanoid.Jump from the
    /// ControlState) reaches this frame's controller step, not the next
    /// rendered frame's (the rest of the requests wait for `game_requests`).
    fn take_server_jumps(&mut self) {
        let Some(s) = self.play.as_mut() else { return };
        let Some(h) = s.character.as_ref().map(|c| c.humanoid) else { return };
        let Some(w) = s.server.as_mut().and_then(|x| x.world.as_mut()) else { return };
        let before = w.requests.jumps.len();
        w.requests.jumps.retain(|j| *j != h);
        if w.requests.jumps.len() != before {
            s.game.jump = true;
        }
    }

    /// One kind of simulation callbacks at `frame`: the server's, then the
    /// client's (Studio 0.749's order on each side; Rustudio runs the two in one
    /// frame).
    fn sim_binds_both(&mut self, mode: RunMode, kind: BindKind, frame: u64) {
        self.with_side(Side::Server, |rt, _, _| rt.sim_binds(kind, frame));
        if mode == RunMode::Play {
            self.with_side(Side::Client, |rt, _, _| rt.sim_binds(kind, frame));
        }
    }

    /// The Animators of both sides step one simulation frame, after the
    /// BindToAnimation callbacks (Roblox's docs: those run "before the
    /// Animators update").
    fn step_animators(&mut self, mode: RunMode, step: f32) {
        let root = self.doc.dom.root_ref();
        let srs = self.doc.find_child(root, "RunService");
        let crs = self.play.as_ref().and_then(|s| s.other_doc.as_ref()).and_then(|cd| {
            let r = cd.dom.root_ref();
            cd.find_child(r, "RunService")
        });
        for (side, rs) in [(Side::Server, srs), (Side::Client, crs)] {
            if side == Side::Client && mode != RunMode::Play {
                continue;
            }
            let Some(rs) = rs else { continue };
            self.with_side(side, |rt, _, _| {
                rt.queue_frame_hook(rs, "PreAnimation", f64::from(step));
                rt.dispatch();
            });
        }
    }

    /// `time()` after the frames run so far, on both sides.
    fn set_both_sim_frames(&mut self, frame: u64) {
        let Some(s) = self.play.as_mut() else { return };
        // (Between `with_side` calls each side's World is parked here.)
        for side in [s.server.as_mut(), s.client.as_mut()].into_iter().flatten() {
            if let Some(w) = side.world.as_mut() {
                w.sim.frame = frame;
            }
        }
    }

    /// Writes from this frame's callbacks (and Stepped / PreSimulation) reach
    /// its world step: `step_play`'s sync after PreSimulation, per
    /// simulation frame.
    fn sim_frame_sync(&mut self) {
        let _s = rustudio_core::bench::scope("p2_stepped_sync");
        if let Some(s) = self.play.as_mut() {
            let vel = s.server.as_mut().and_then(|server| server.world.as_mut()).map(|w| std::mem::take(&mut w.velocity_requests)).unwrap_or_default();
            s.physics.sync(&mut self.doc);
            if let Some(c) = s.other_doc.as_mut() {
                s.physics.follow_client(&self.doc, c, &s.map.c2s);
            }
            for (r, v) in vel {
                s.physics.set_velocity(r, v);
            }
        }
        if let Some((model, seat, seat_root)) = self
            .play
            .as_ref()
            .and_then(|s| s.character.as_ref())
            .and_then(|c| c.seat.map(|seat| (c.model, seat)))
            .and_then(|(m, seat)| self.seat_root_xform().map(|xf| (m, seat, xf)))
        {
            if let Some(s) = self.play.as_mut() {
                s.physics.seat_humanoid(model, Some((seat, seat_root)));
            }
        }
    }
}
