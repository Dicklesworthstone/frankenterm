//! Interactive tutorial and learning CLI handler (`ft learn ...`).
//!
//! Extracted from `main.rs` as part of the `ft-mgy5t2.25` / `ft-xxfwy.26`
//! CLI modularization track.

/// Handle `ft learn` command for interactive tutorials.
#[allow(clippy::fn_params_excessive_bools)]
pub(crate) fn handle_learn_command(
    track: Option<String>,
    status: bool,
    achievements: bool,
    reset: bool,
    complete: bool,
    skip: bool,
    json: bool,
) -> anyhow::Result<()> {
    use frankenterm_core::learn::{TutorialEngine, TutorialEvent, TutorialStatus};

    let mut engine = TutorialEngine::load_or_create()?;

    // Handle reset
    if reset {
        engine.handle_event(TutorialEvent::Reset)?;
        engine.save()?;
        if json {
            println!(r#"{{"reset": true}}"#);
        } else {
            println!("Tutorial progress has been reset.");
        }
        return Ok(());
    }

    // Handle achievements
    if achievements {
        if json {
            let collection = engine.achievement_collection();
            println!("{}", serde_json::to_string_pretty(&collection)?);
        } else {
            println!("{}", engine.format_achievement_list());
        }
        return Ok(());
    }

    // Handle status
    if status {
        let status: TutorialStatus = (&engine).into();
        if json {
            println!("{}", serde_json::to_string_pretty(&status)?);
        } else {
            println!("ft learn --status\n");
            println!(
                "Overall Progress: {}/{} exercises",
                status.completed_exercises, status.total_exercises
            );
            println!("Achievements: {}", status.achievements_earned);
            println!("Time spent: {} minutes\n", status.total_time_minutes);

            println!("Tracks:");
            for t in &status.tracks {
                let marker = if t.is_complete { "✓" } else { " " };
                println!("  [{marker}] {} ({}/{})", t.name, t.completed, t.total);
            }

            if let Some(current) = &status.current_track {
                println!("\nCurrent track: {}", current);
            }
            if let Some(exercise) = &status.current_exercise {
                println!("Current exercise: {}", exercise);
            }
        }
        return Ok(());
    }

    // Handle complete or skip flags
    if complete || skip {
        if let Some(exercise_id) = engine.state().current_exercise.clone() {
            let track_id = engine.state().current_track.clone();
            let before_count = engine.state().achievements.len();
            let event = if complete {
                TutorialEvent::CompleteExercise(exercise_id.clone())
            } else {
                TutorialEvent::SkipExercise(exercise_id.clone())
            };
            engine.handle_event(event)?;
            engine.save()?;

            if json {
                let action = if complete { "completed" } else { "skipped" };
                let new_achievements: Vec<_> = engine
                    .state()
                    .achievements
                    .iter()
                    .skip(before_count)
                    .collect();
                let response = serde_json::json!({
                    "exercise": exercise_id,
                    "action": action,
                    "new_achievements": new_achievements,
                });
                println!("{}", response);
            } else {
                let action = if complete { "completed" } else { "skipped" };
                println!("Exercise {} {}!", exercise_id, action);

                // Show any newly unlocked achievements
                for achievement in engine.state().achievements.iter().skip(before_count) {
                    println!(
                        "\n{}",
                        TutorialEngine::format_achievement_unlock(achievement)
                    );
                }

                // Show next exercise or completion
                if let Some(next) = engine.current_exercise() {
                    println!("\nNext exercise: {}", next.title);
                    if let Some(tid) = &track_id {
                        println!("Run: ft learn {} to continue", tid);
                    }
                } else if let Some(tid) = &track_id {
                    if engine.is_track_complete(tid) {
                        println!("\nTrack '{}' complete!", tid);
                    }
                }
            }
            return Ok(());
        }
        anyhow::bail!("No exercise in progress. Start a track first with: ft learn <track>");
    }

    // Handle track selection or show menu
    if let Some(track_id) = track {
        // Validate track exists
        if engine.get_track(&track_id).is_none() {
            let available: Vec<_> = engine.tracks().iter().map(|t| t.id.as_str()).collect();
            anyhow::bail!(
                "Unknown track '{}'. Available tracks: {}",
                track_id,
                available.join(", ")
            );
        }

        engine.handle_event(TutorialEvent::StartTrack(track_id.clone()))?;
        engine.save()?;

        // Show current exercise
        if let Some(exercise) = engine.current_exercise() {
            if json {
                println!("{}", serde_json::to_string_pretty(&exercise)?);
            } else {
                let (completed, total) = engine.track_progress(&track_id);
                println!("ft learn {}\n", track_id);
                println!(
                    "Track: {} ({}/{})",
                    engine
                        .get_track(&track_id)
                        .map(|t| t.name.as_str())
                        .unwrap_or(&track_id),
                    completed,
                    total
                );
                println!("\n--- Exercise: {} ---\n", exercise.title);
                println!("{}\n", exercise.description);
                println!("Instructions:");
                for (i, step) in exercise.instructions.iter().enumerate() {
                    println!("  {}. {}", i + 1, step);
                }
                println!("\nWhen done, run: ft learn --complete");
            }
        } else {
            // Track complete
            if json {
                let response = serde_json::json!({
                    "track": track_id,
                    "complete": true
                });
                println!("{}", response);
            } else {
                println!("Track '{}' is complete!", track_id);
            }
        }
    } else {
        // Show track selection
        engine.handle_event(TutorialEvent::Heartbeat)?;
        engine.save()?;

        if json {
            let status: TutorialStatus = (&engine).into();
            println!("{}", serde_json::to_string_pretty(&status)?);
        } else {
            println!("ft learn\n");
            println!("Welcome to the FrankenTerm tutorial!\n");
            println!("Available tracks:\n");

            for track in engine.tracks() {
                let (completed, total) = engine.track_progress(&track.id);
                let status_marker = if engine.is_track_complete(&track.id) {
                    "✓"
                } else if completed > 0 {
                    "…"
                } else {
                    " "
                };
                println!(
                    "  [{status_marker}] {} - {} (~{} min)",
                    track.id, track.description, track.estimated_minutes
                );
                println!("      Progress: {}/{}", completed, total);
            }

            println!("\nTo start a track, run: ft learn <track>");
            println!("Example: ft learn basics");

            if let Some(current) = engine.state().current_track.as_ref() {
                println!("\nResume your current track: ft learn {}", current);
            }
        }
    }

    Ok(())
}
