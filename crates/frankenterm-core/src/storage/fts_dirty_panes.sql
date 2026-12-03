-- Derived incremental-FTS work frontier. Posting/progress transactions own
-- marker retirement; appends own admission. These triggers deliberately stay
-- installed when synchronous FTS posting triggers are deferred.
CREATE TABLE IF NOT EXISTS fts_dirty_panes (
    pane_id INTEGER PRIMARY KEY REFERENCES panes(pane_id) ON DELETE CASCADE
);

CREATE TRIGGER IF NOT EXISTS output_segments_fts_dirty_ai
AFTER INSERT ON output_segments BEGIN
    -- A pane may restart its sequence after retained output is retired. A
    -- cursor from that older sequence must not hide a newly allocated row.
    DELETE FROM fts_pane_progress
    WHERE pane_id = NEW.pane_id AND last_indexed_seq >= NEW.seq;
    INSERT INTO fts_dirty_panes (pane_id)
    SELECT NEW.pane_id
    WHERE NOT EXISTS (SELECT 1 FROM fts_dirty_panes WHERE pane_id = NEW.pane_id);
END;

CREATE TRIGGER IF NOT EXISTS output_segments_fts_dirty_ad
AFTER DELETE ON output_segments BEGIN
    -- Controlled deferred retention removes exact postings before base rows.
    -- A raw/cascading delete that leaves a posting requires atomic recovery.
    UPDATE fts_index_state SET index_version = 0, last_full_rebuild_at = NULL
    WHERE EXISTS (SELECT 1 FROM output_segments_fts_docsize WHERE id = OLD.id)
      AND NOT EXISTS (
          SELECT 1 FROM sqlite_master
          WHERE type = 'trigger' AND name = 'output_segments_ad'
      );
    DELETE FROM fts_dirty_panes
    WHERE pane_id = OLD.pane_id AND NOT EXISTS (
        SELECT 1 FROM output_segments
        WHERE pane_id = OLD.pane_id
          AND seq > COALESCE((
              SELECT last_indexed_seq FROM fts_pane_progress
              WHERE pane_id = OLD.pane_id
          ), -1)
    );
END;

CREATE TRIGGER IF NOT EXISTS output_segments_fts_dirty_au
AFTER UPDATE OF pane_id, seq, content ON output_segments
WHEN NEW.pane_id != OLD.pane_id OR NEW.seq != OLD.seq OR NEW.content != OLD.content
BEGIN
    -- A cursor rewind cannot repair stale terms for an already indexed row.
    -- Never bless a partial index after deferred in-place content mutation.
    UPDATE fts_index_state SET index_version = 0, last_full_rebuild_at = NULL
    WHERE NEW.content != OLD.content
      AND EXISTS (SELECT 1 FROM output_segments_fts_docsize WHERE id = OLD.id)
      AND NOT EXISTS (
          SELECT 1 FROM sqlite_master
          WHERE type = 'trigger' AND name = 'output_segments_au'
      );
    DELETE FROM fts_pane_progress WHERE pane_id IN (OLD.pane_id, NEW.pane_id);
    INSERT INTO fts_dirty_panes (pane_id)
    SELECT pane_id FROM panes
    WHERE pane_id IN (OLD.pane_id, NEW.pane_id)
      AND EXISTS (SELECT 1 FROM output_segments WHERE pane_id = panes.pane_id)
      AND NOT EXISTS (SELECT 1 FROM fts_dirty_panes WHERE pane_id = panes.pane_id);
    DELETE FROM fts_dirty_panes
    WHERE pane_id = OLD.pane_id
      AND NOT EXISTS (SELECT 1 FROM output_segments WHERE pane_id = OLD.pane_id);
END;

CREATE TRIGGER IF NOT EXISTS fts_pane_progress_dirty_ai
AFTER INSERT ON fts_pane_progress BEGIN
    INSERT INTO fts_dirty_panes (pane_id)
    SELECT NEW.pane_id WHERE EXISTS (
        SELECT 1 FROM output_segments
        WHERE pane_id = NEW.pane_id AND seq > NEW.last_indexed_seq
    ) AND NOT EXISTS (SELECT 1 FROM fts_dirty_panes WHERE pane_id = NEW.pane_id);
    DELETE FROM fts_dirty_panes
    WHERE pane_id = NEW.pane_id AND NOT EXISTS (
        SELECT 1 FROM output_segments
        WHERE pane_id = NEW.pane_id AND seq > NEW.last_indexed_seq
    );
END;

CREATE TRIGGER IF NOT EXISTS fts_pane_progress_dirty_au
AFTER UPDATE ON fts_pane_progress BEGIN
    INSERT INTO fts_dirty_panes (pane_id)
    SELECT panes.pane_id FROM panes
    WHERE panes.pane_id IN (OLD.pane_id, NEW.pane_id) AND EXISTS (
        SELECT 1 FROM output_segments
        WHERE pane_id = panes.pane_id
          AND seq > COALESCE((
              SELECT last_indexed_seq FROM fts_pane_progress
              WHERE pane_id = panes.pane_id
          ), -1)
    ) AND NOT EXISTS (SELECT 1 FROM fts_dirty_panes WHERE pane_id = panes.pane_id);
    DELETE FROM fts_dirty_panes
    WHERE pane_id IN (OLD.pane_id, NEW.pane_id) AND NOT EXISTS (
        SELECT 1 FROM output_segments
        WHERE pane_id = fts_dirty_panes.pane_id
          AND seq > COALESCE((
              SELECT last_indexed_seq FROM fts_pane_progress
              WHERE pane_id = fts_dirty_panes.pane_id
          ), -1)
    );
END;

CREATE TRIGGER IF NOT EXISTS fts_pane_progress_dirty_ad
AFTER DELETE ON fts_pane_progress BEGIN
    INSERT INTO fts_dirty_panes (pane_id)
    SELECT OLD.pane_id
    WHERE EXISTS (SELECT 1 FROM panes WHERE pane_id = OLD.pane_id)
      AND EXISTS (SELECT 1 FROM output_segments WHERE pane_id = OLD.pane_id)
      AND NOT EXISTS (SELECT 1 FROM fts_dirty_panes WHERE pane_id = OLD.pane_id);
END;

-- Installation/recovery is the only population-wide pass. Steady-state
-- discovery seeks the frontier, and each trigger seeks one pane/sequence range.
-- Progress and pending/version authority are preserved exactly.
INSERT OR IGNORE INTO fts_dirty_panes (pane_id)
SELECT panes.pane_id FROM panes
LEFT JOIN fts_pane_progress AS progress ON progress.pane_id = panes.pane_id
WHERE EXISTS (
    SELECT 1 FROM output_segments
    WHERE pane_id = panes.pane_id AND seq > COALESCE(progress.last_indexed_seq, -1)
);
