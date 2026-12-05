package repository

import (
	"context"
	"fmt"
	"net/url"
	"slices"
	"strings"
	"sync/atomic"
	"time"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgxpool"
	"github.com/simstech/amp-api/internal/domain"
	"github.com/simstech/amp-api/internal/secretbox"
)

// Repo is a thin wrapper around pgxpool.
// No ORM — just plain SQL. Fast to understand, easy to debug.
type Repo struct {
	db *pgxpool.Pool
	// signupDomains limits first sign-ins (see SetSignupDomains).
	signupDomains []string
	// secretsKeys seals the secrets stored in the database (webhook auth
	// headers and signing secrets, #2441); see SetSecretsKeys. Atomic: the
	// webhook dispatcher reads it while a key change (startup, tests) sets
	// it.
	secretsKeys atomic.Pointer[secretbox.Keyring]
}

// MinDefaultPoolConns is the smallest pool New makes when DATABASE_URL
// doesn't set pool_max_conns. pgxpool's own default is max(4, NumCPU):
// only 4 on a small host, which the background jobs (audit checkpoints and
// retention, KB backfill and reconciler, webhook dispatcher, scheduled
// tickets, cluster heartbeat and relay) can fill on their own and leave
// requests waiting (#2598). An explicit pool_max_conns always wins.
const MinDefaultPoolConns = 16

func New(ctx context.Context, dsn string) (*Repo, error) {
	cfg, err := pgxpool.ParseConfig(dsn)
	if err != nil {
		return nil, fmt.Errorf("parse database url: %w", err)
	}
	if !hasPoolMaxConns(dsn) && cfg.MaxConns < MinDefaultPoolConns {
		cfg.MaxConns = MinDefaultPoolConns
	}
	applyDBWaitBounds(cfg)
	pool, err := pgxpool.NewWithConfig(ctx, cfg)
	if err != nil {
		return nil, fmt.Errorf("connect to postgres: %w", err)
	}
	if err := pool.Ping(ctx); err != nil {
		return nil, fmt.Errorf("ping postgres: %w", err)
	}
	return &Repo{db: pool}, nil
}

// Default bounds on how long amp-api waits on Postgres (#6140). Without
// them one stuck statement, a lock queue behind a long transaction, or an
// exhausted pool holds a request (and its pooled connection) indefinitely,
// and over days that starves the pool. Each server-side default yields to a
// value the DSN sets (statement_timeout=…, lock_timeout=…, or -c in options).
const (
	DefaultStatementTimeout = "30s"
	DefaultLockTimeout      = "10s"
	// DefaultAcquireTimeout bounds waiting for a free pooled connection.
	DefaultAcquireTimeout = 10 * time.Second
	// DefaultConnectTimeout bounds dialing a new connection when the DSN
	// sets no connect_timeout.
	DefaultConnectTimeout = 10 * time.Second
)

// applyDBWaitBounds sets the default statement_timeout and lock_timeout as
// startup parameters of every connection the pool opens (and of the
// dedicated connections TryNamedLock copies from this config), a connect
// timeout, and a deadline on acquiring a pooled connection.
//
// The LISTEN connection (Listen, cluster.go) is unaffected: it blocks in
// WaitForNotification, which runs no statement, so statement_timeout never
// fires; its one statement, LISTEN, takes no lock. RunMigrations turns both
// timeouts off for its own session (see there).
func applyDBWaitBounds(cfg *pgxpool.Config) {
	rp := cfg.ConnConfig.RuntimeParams
	for name, def := range map[string]string{
		"statement_timeout": DefaultStatementTimeout,
		"lock_timeout":      DefaultLockTimeout,
	} {
		if _, set := rp[name]; !set && !strings.Contains(rp["options"], name) {
			rp[name] = def
		}
	}
	if cfg.ConnConfig.ConnectTimeout == 0 {
		cfg.ConnConfig.ConnectTimeout = DefaultConnectTimeout
	}
	if cfg.ConnConfig.Tracer == nil {
		cfg.ConnConfig.Tracer = acquireDeadline{limit: DefaultAcquireTimeout}
	}
}

// acquireDeadline bounds pgxpool.Pool.Acquire. pgxpool (v5.7) has no
// acquire-timeout setting, but Acquire waits with the context its
// AcquireTracer's TraceAcquireStart returns, and only for the acquire:
// Query, Exec and Begin go on with the caller's own context. So a deadline
// added here limits the wait for a free connection without shortening the
// work done on it. TraceAcquireEnd releases the timer.
type acquireDeadline struct{ limit time.Duration }

type acquireCancelKey struct{}

func (a acquireDeadline) TraceAcquireStart(ctx context.Context, _ *pgxpool.Pool, _ pgxpool.TraceAcquireStartData) context.Context {
	if d, ok := ctx.Deadline(); ok && time.Until(d) <= a.limit {
		return ctx
	}
	ctx, cancel := context.WithTimeout(ctx, a.limit)
	return context.WithValue(ctx, acquireCancelKey{}, cancel)
}

func (acquireDeadline) TraceAcquireEnd(ctx context.Context, _ *pgxpool.Pool, _ pgxpool.TraceAcquireEndData) {
	if cancel, ok := ctx.Value(acquireCancelKey{}).(context.CancelFunc); ok {
		cancel()
	}
}

// pgx.QueryTracer is the type of ConnConfig.Tracer; queries aren't traced.
func (acquireDeadline) TraceQueryStart(ctx context.Context, _ *pgx.Conn, _ pgx.TraceQueryStartData) context.Context {
	return ctx
}

func (acquireDeadline) TraceQueryEnd(context.Context, *pgx.Conn, pgx.TraceQueryEndData) {}

// hasPoolMaxConns reports whether dsn (URL or keyword/value form) sets
// pool_max_conns.
func hasPoolMaxConns(dsn string) bool {
	if u, err := url.Parse(dsn); err == nil && (u.Scheme == "postgres" || u.Scheme == "postgresql") {
		return u.Query().Has("pool_max_conns")
	}
	for _, f := range strings.Fields(dsn) {
		if k, _, ok := strings.Cut(f, "="); ok && strings.TrimSpace(k) == "pool_max_conns" {
			return true
		}
	}
	return false
}

// Migration is one versioned schema change, applied at most once.
type Migration struct {
	Version string // e.g. "004_orgs_teams" — ordering and identity
	SQL     string
}

// migrationLockKey is the pg_advisory_lock key serialising RunMigrations
// across processes (replicas starting together, parallel test packages).
const migrationLockKey = 0x616d70 // "amp"

// RunMigrations applies, in order, each migration not yet recorded in
// schema_migrations, each in its own transaction.
//
// Before this existed, every migration file was re-run on every startup,
// which only works for idempotent DDL. Migrations 001–003 are written that
// way, so on an existing database they simply run once more and get
// recorded; from then on everything (including one-time backfills) runs
// exactly once.
func (r *Repo) RunMigrations(ctx context.Context, migrations []Migration) error {
	conn, err := r.db.Acquire(ctx)
	if err != nil {
		return fmt.Errorf("acquire connection: %w", err)
	}
	defer conn.Release()

	// The pool's statement_timeout and lock_timeout (applyDBWaitBounds) don't
	// fit migrations: a replica waits on the advisory lock for as long as
	// another replica migrates (lock_timeout covers advisory locks too), and
	// a backfill may run longer than a request should. Turn both off for
	// this session, and restore the connection's defaults before it goes
	// back to the pool (deferred after Release, so it runs first).
	defer func() {
		rctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
		defer cancel()
		if _, err := conn.Exec(rctx, `RESET statement_timeout`); err != nil {
			conn.Conn().Close(rctx) //nolint:errcheck // a closed conn is dropped by the pool, not reused without the timeouts
			return
		}
		if _, err := conn.Exec(rctx, `RESET lock_timeout`); err != nil {
			conn.Conn().Close(rctx) //nolint:errcheck
		}
	}()
	if _, err := conn.Exec(ctx, `SET statement_timeout = 0`); err != nil {
		return fmt.Errorf("disable statement_timeout for migrations: %w", err)
	}
	if _, err := conn.Exec(ctx, `SET lock_timeout = 0`); err != nil {
		return fmt.Errorf("disable lock_timeout for migrations: %w", err)
	}

	if _, err := conn.Exec(ctx, `SELECT pg_advisory_lock($1)`, migrationLockKey); err != nil {
		return fmt.Errorf("migration lock: %w", err)
	}
	defer conn.Exec(context.Background(), `SELECT pg_advisory_unlock($1)`, migrationLockKey) //nolint:errcheck

	if _, err := conn.Exec(ctx, `CREATE TABLE IF NOT EXISTS schema_migrations (
		version    TEXT PRIMARY KEY,
		applied_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
	)`); err != nil {
		return fmt.Errorf("create schema_migrations: %w", err)
	}

	for _, m := range migrations {
		var applied bool
		if err := conn.QueryRow(ctx, `SELECT EXISTS (SELECT 1 FROM schema_migrations WHERE version = $1)`, m.Version).Scan(&applied); err != nil {
			return fmt.Errorf("check migration %s: %w", m.Version, err)
		}
		if applied {
			continue
		}
		tx, err := conn.Begin(ctx)
		if err != nil {
			return err
		}
		if _, err := tx.Exec(ctx, m.SQL); err != nil {
			tx.Rollback(ctx) //nolint:errcheck
			return fmt.Errorf("migration %s: %w", m.Version, err)
		}
		if _, err := tx.Exec(ctx, `INSERT INTO schema_migrations (version) VALUES ($1)`, m.Version); err != nil {
			tx.Rollback(ctx) //nolint:errcheck
			return fmt.Errorf("record migration %s: %w", m.Version, err)
		}
		if err := tx.Commit(ctx); err != nil {
			return fmt.Errorf("commit migration %s: %w", m.Version, err)
		}
	}
	return nil
}

func (r *Repo) Close() { r.db.Close() }

// ---- Column lists and scanners ----
// Every read of a project/epic/story/task goes through these so new
// columns can't be forgotten in one of the many queries.

type rowScanner interface{ Scan(dest ...any) error }

const projectCols = `id, name, code, description, state, org_id, created_by, open_reassign, plan_approved_at, plan_approved_by, require_plan_approval, metadata, created_at, updated_at,
	require_merge, require_merge_since, not_started_flag_minutes, not_started_return_minutes, receipts_mode, receipts_min_level,
	decision_escalation_minutes, decision_escalation_raise_priority, decision_backup_decider`

func scanProject(row rowScanner, p *domain.Project) error {
	return row.Scan(&p.ID, &p.Name, &p.Code, &p.Description, &p.State, &p.OrgID, &p.CreatedBy, &p.OpenReassign,
		&p.PlanApprovedAt, &p.PlanApprovedBy, &p.RequirePlanApproval, &p.Metadata, &p.CreatedAt, &p.UpdatedAt,
		&p.RequireMerge, &p.RequireMergeSince, &p.NotStartedFlagMinutes, &p.NotStartedReturnMinutes, &p.ReceiptsMode, &p.ReceiptsMinLevel,
		&p.DecisionEscalationMinutes, &p.DecisionEscalationRaisePriority, &p.DecisionBackupDecider)
}

const epicCols = `e.id, e.project_id, e.name, e.description, e.state, e.priority, e.created_by,
	COALESCE((SELECT array_agg(o.user_id ORDER BY o.user_id) FROM epic_owners o WHERE o.epic_id = e.id), '{}'),
	e.metadata, e.created_at, e.updated_at`

func scanEpic(row rowScanner, e *domain.Epic) error {
	return row.Scan(&e.ID, &e.ProjectID, &e.Name, &e.Description, &e.State, &e.Priority, &e.CreatedBy, &e.OwnerIDs, &e.Metadata, &e.CreatedAt, &e.UpdatedAt)
}

const storyCols = `s.id, s.project_id, s.epic_id, s.name, s.description, s.acceptance_criteria, s.state, s.priority, s.created_by,
	COALESCE((SELECT array_agg(o.user_id ORDER BY o.user_id) FROM story_owners o WHERE o.story_id = s.id), '{}'),
	s.metadata, s.created_at, s.updated_at`

func scanStory(row rowScanner, st *domain.Story) error {
	return row.Scan(&st.ID, &st.ProjectID, &st.EpicID, &st.Name, &st.Description, &st.AcceptanceCriteria, &st.State, &st.Priority, &st.CreatedBy, &st.OwnerIDs, &st.Metadata, &st.CreatedAt, &st.UpdatedAt)
}

const taskCols = `id, project_id, epic_id, story_id, name, description, acceptance_criteria, state, priority,
	assigned_to, agent_id, dispatched_at, completed_at, block_reason, start_at, created_by, owner_user_id, metadata, created_at, updated_at,
	performer, human_reason, ready_at, planned_at, approved_at, approved_by, approved_for,
	merge_required, merge_state, merged_at, merge_source,
	dispatch_id, started_at, started_by, returned_at, returned_reason, block_question,
	decide_by, decide_by_escalated_at`

// taskFields are the scan targets for taskCols, in order.
func taskFields(t *domain.Task) []any {
	return []any{
		&t.ID, &t.ProjectID, &t.EpicID, &t.StoryID,
		&t.Name, &t.Description, &t.AcceptanceCriteria,
		&t.State, &t.Priority,
		&t.AssignedTo, &t.AgentID, &t.DispatchedAt, &t.CompletedAt, &t.BlockReason, &t.StartAt,
		&t.CreatedBy, &t.OwnerUserID, &t.Metadata,
		&t.CreatedAt, &t.UpdatedAt,
		&t.Performer, &t.HumanReason, &t.ReadyAt, &t.PlannedAt, &t.ApprovedAt, &t.ApprovedBy, &t.ApprovedFor,
		&t.MergeRequired, &t.MergeState, &t.MergedAt, &t.MergeSource,
		&t.DispatchID, &t.StartedAt, &t.StartedBy, &t.ReturnedAt, &t.ReturnedReason, &t.Question,
		&t.DecideBy, &t.DecideByEscalatedAt,
	}
}

func scanTask(row rowScanner, t *domain.Task) error {
	if err := row.Scan(taskFields(t)...); err != nil {
		return err
	}
	// Derived on read, never stored (AMP #2801): a ticket in progress with
	// no started_at is "dispatched, not started", and its age is how long it
	// has waited for a worker. Both come from the row, so every read gets
	// them without doing the arithmetic itself.
	t.Phase = domain.PhaseOf(t.State, t.StartedAt)
	if t.Phase == domain.PhaseNotStarted {
		from := t.UpdatedAt
		if t.DispatchedAt != nil {
			from = *t.DispatchedAt
		}
		if m := int(time.Since(from).Minutes()); m > 0 {
			t.NotStartedMinutes = m
		}
	}
	return nil
}

func collect[T any](rows pgx.Rows, scan func(rowScanner, *T) error) ([]T, error) {
	defer rows.Close()
	out := make([]T, 0)
	for rows.Next() {
		var v T
		if err := scan(rows, &v); err != nil {
			return nil, err
		}
		out = append(out, v)
	}
	return out, rows.Err()
}

// ---- Projects ----

// CreateProject inserts the project and, when req.TeamID is set, links that
// team as its owner in the same transaction.
func (r *Repo) CreateProject(ctx context.Context, req domain.CreateProjectRequest) (*domain.Project, error) {
	tx, err := r.db.Begin(ctx)
	if err != nil {
		return nil, err
	}
	defer tx.Rollback(ctx) //nolint:errcheck
	p := &domain.Project{}
	err = scanProject(tx.QueryRow(ctx,
		`INSERT INTO projects (name, code, description, org_id, created_by, metadata)
		 VALUES ($1, $2, $3, $4, $5, $6)
		 RETURNING `+projectCols,
		req.Name, req.Code, req.Description, req.OrgID, req.CreatedBy, metaOrEmpty(req.Metadata),
	), p)
	if isUniqueViolation(err) {
		return nil, conflictf("project code %q already exists", req.Code)
	}
	if err != nil {
		return nil, err
	}
	if req.TeamID != nil {
		if _, err := tx.Exec(ctx, `INSERT INTO project_teams (project_id, team_id, role) VALUES ($1, $2, 'owner')`, p.ID, *req.TeamID); err != nil {
			return nil, err
		}
	}
	return p, tx.Commit(ctx)
}

func (r *Repo) GetProject(ctx context.Context, id int) (*domain.Project, error) {
	p := &domain.Project{}
	err := scanProject(r.db.QueryRow(ctx, `SELECT `+projectCols+` FROM projects WHERE id = $1`, id), p)
	if err == pgx.ErrNoRows {
		return nil, fmt.Errorf("project %d not found", id)
	}
	return p, err
}

func (r *Repo) ListProjects(ctx context.Context) ([]domain.Project, error) {
	rows, err := r.db.Query(ctx, `SELECT `+projectCols+` FROM projects WHERE state = 'active' ORDER BY id`)
	if err != nil {
		return nil, err
	}
	return r.withOrgNames(ctx, rows)
}

// withOrgNames collects project rows and fills in each project's OrgName.
func (r *Repo) withOrgNames(ctx context.Context, rows pgx.Rows) ([]domain.Project, error) {
	ps, err := collect(rows, scanProject)
	if err != nil || len(ps) == 0 {
		return ps, err
	}
	orows, err := r.db.Query(ctx, `SELECT id, name FROM orgs`)
	if err != nil {
		return nil, err
	}
	defer orows.Close()
	names := map[int]string{}
	for orows.Next() {
		var id int
		var name string
		if err := orows.Scan(&id, &name); err != nil {
			return nil, err
		}
		names[id] = name
	}
	if err := orows.Err(); err != nil {
		return nil, err
	}
	for i := range ps {
		if ps[i].OrgID != nil {
			ps[i].OrgName = names[*ps[i].OrgID]
		}
	}
	return ps, nil
}

func (r *Repo) ArchiveProject(ctx context.Context, id int) (*domain.Project, error) {
	return r.setProjectState(ctx, id, domain.ProjectStateArchived)
}

func (r *Repo) RestoreProject(ctx context.Context, id int) (*domain.Project, error) {
	return r.setProjectState(ctx, id, domain.ProjectStateActive)
}

// SetProjectOpenReassign turns the project's open-reassign setting on or off.
func (r *Repo) SetProjectOpenReassign(ctx context.Context, id int, on bool) (*domain.Project, error) {
	return r.UpdateProject(ctx, id, domain.ProjectSettings{OpenReassign: &on})
}

// UpdateProject changes the settings that are set (nil fields are kept).
func (r *Repo) UpdateProject(ctx context.Context, id int, u domain.ProjectSettings) (*domain.Project, error) {
	set, remove, err := u.Metadata.Split()
	if err != nil {
		return nil, err
	}
	p := &domain.Project{}
	err = scanProject(r.db.QueryRow(ctx,
		`UPDATE projects SET
		   name = COALESCE($2, name),
		   description = COALESCE($3, description),
		   open_reassign = COALESCE($4, open_reassign),
		   metadata = (metadata || $5::jsonb) - $6::text[],
		   require_plan_approval = COALESCE($7, require_plan_approval),
		   require_merge_since = CASE WHEN $8::bool AND NOT require_merge THEN NOW() ELSE require_merge_since END,
		   require_merge = COALESCE($8, require_merge),
		   not_started_flag_minutes = COALESCE($9, not_started_flag_minutes),
		   not_started_return_minutes = COALESCE($10, not_started_return_minutes),
		   receipts_mode = COALESCE($11, receipts_mode),
		   receipts_min_level = COALESCE($12, receipts_min_level),
		   decision_escalation_minutes = COALESCE($13, decision_escalation_minutes),
		   decision_escalation_raise_priority = COALESCE($14, decision_escalation_raise_priority),
		   decision_backup_decider = CASE WHEN $15::int IS NULL THEN decision_backup_decider
		                                  WHEN $15::int = 0 THEN NULL ELSE $15::int END,
		   updated_at = NOW()
		 WHERE id = $1 RETURNING `+projectCols,
		id, u.Name, u.Description, u.OpenReassign, set, removeOrEmpty(remove), u.RequirePlanApproval, u.RequireMerge,
		u.NotStartedFlagMinutes, u.NotStartedReturnMinutes, u.ReceiptsMode, u.ReceiptsMinLevel,
		u.DecisionEscalationMinutes, u.DecisionEscalationRaisePriority, u.DecisionBackupDecider,
	), p)
	if err == pgx.ErrNoRows {
		return nil, fmt.Errorf("project %d not found", id)
	}
	return p, err
}

// RecordPlanApproval stamps the project's last plan approval: when (now,
// on clock_timestamp()) and by whom. Since AMP #2198 it is informational
// (shown as "last approved ... by"); each ticket carries its own approval
// (ApproveTask), which is what gates work.
func (r *Repo) RecordPlanApproval(ctx context.Context, id int, by *int) (*domain.Project, error) {
	p := &domain.Project{}
	err := scanProject(r.db.QueryRow(ctx, `UPDATE projects SET
		   plan_approved_at = clock_timestamp(), plan_approved_by = $2, updated_at = NOW()
		 WHERE id = $1 RETURNING `+projectCols, id, by), p)
	if err == pgx.ErrNoRows {
		return nil, fmt.Errorf("project %d not found", id)
	}
	return p, err
}

// ApproveTask records that user by approved ticket id's plan as it is now:
// approved_at = clock_timestamp() (the clock planned_at is written with),
// approved_by = by. With asOf set it approves only while planned_at is at
// or before asOf (the newest planned_at the person saw); it returns nil,
// nil when that no longer holds. approved_for becomes whose ticket it is
// at that moment (owner, else creator), returned with it (AMP #2218).
// approved_snapshot keeps the ticket's text and dependencies as approved,
// so a later re-plan can be shown as a diff (AMP #2483, ApprovedSnapshots).
// Callers go through the task actor
// (MsgApproveTask), which keeps its copy of the ticket in step.
func (r *Repo) ApproveTask(ctx context.Context, id int, by *int, asOf *time.Time) (*time.Time, *int, error) {
	var at time.Time
	var forUser *int
	err := r.db.QueryRow(ctx, `UPDATE tasks SET approved_at = clock_timestamp(), approved_by = $2,
		       approved_for = COALESCE(owner_user_id, created_by),
		       approved_snapshot = jsonb_build_object(
		           'name', name, 'description', description, 'acceptance_criteria', acceptance_criteria,
		           'dependency_ids', COALESCE((SELECT jsonb_agg(td.depends_on ORDER BY td.depends_on)
		                                         FROM task_dependencies td WHERE td.task_id = tasks.id), '[]'::jsonb))
		WHERE id = $1 AND ($3::timestamptz IS NULL OR planned_at <= $3::timestamptz)
		RETURNING approved_at, approved_for`, id, by, asOf).Scan(&at, &forUser)
	if err == pgx.ErrNoRows {
		return nil, nil, nil
	}
	if err != nil {
		return nil, nil, err
	}
	return &at, forUser, nil
}

// AwaitingTask is an open ticket waiting for a person to approve its plan.
type AwaitingTask struct {
	ID          int  `json:"task_id"`
	OwnerUserID *int `json:"owner_user_id"`
	CreatedBy   *int `json:"-"`
}

// TasksAwaitingApproval lists the project's open (not completed) tickets
// that aren't approved as planned now (approved_at unset or before
// planned_at), by id, with their owners.
func (r *Repo) TasksAwaitingApproval(ctx context.Context, projectID int) ([]AwaitingTask, error) {
	rows, err := r.db.Query(ctx, `SELECT id, owner_user_id, created_by FROM tasks
		WHERE project_id = $1 AND state <> 'completed' AND (approved_at IS NULL OR approved_at < planned_at)
		ORDER BY id`, projectID)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	out := []AwaitingTask{}
	for rows.Next() {
		var a AwaitingTask
		if err := rows.Scan(&a.ID, &a.OwnerUserID, &a.CreatedBy); err != nil {
			return nil, err
		}
		out = append(out, a)
	}
	return out, rows.Err()
}

func (r *Repo) setProjectState(ctx context.Context, id int, state domain.ProjectState) (*domain.Project, error) {
	p := &domain.Project{}
	err := scanProject(r.db.QueryRow(ctx,
		`UPDATE projects SET state = $1, updated_at = NOW() WHERE id = $2 RETURNING `+projectCols,
		state, id,
	), p)
	if err == pgx.ErrNoRows {
		return nil, fmt.Errorf("project %d not found", id)
	}
	return p, err
}

func (r *Repo) ListArchivedProjects(ctx context.Context) ([]domain.Project, error) {
	rows, err := r.db.Query(ctx, `SELECT `+projectCols+` FROM projects WHERE state = 'archived' ORDER BY id`)
	if err != nil {
		return nil, err
	}
	return r.withOrgNames(ctx, rows)
}

// ---- Epics ----

// CreateEpic inserts the epic and, when it has a creator, makes them its
// first owner.
func (r *Repo) CreateEpic(ctx context.Context, req domain.CreateEpicRequest) (*domain.Epic, error) {
	tx, err := r.db.Begin(ctx)
	if err != nil {
		return nil, err
	}
	defer tx.Rollback(ctx) //nolint:errcheck
	var id int
	if err := tx.QueryRow(ctx,
		`INSERT INTO epics (project_id, name, description, priority, created_by, metadata)
		 VALUES ($1, $2, $3, $4, $5, $6) RETURNING id`,
		req.ProjectID, req.Name, req.Description, req.Priority, req.CreatedBy, metaOrEmpty(req.Metadata),
	).Scan(&id); err != nil {
		return nil, err
	}
	if req.CreatedBy != nil {
		if _, err := tx.Exec(ctx, `INSERT INTO epic_owners (epic_id, user_id) VALUES ($1, $2) ON CONFLICT DO NOTHING`, id, *req.CreatedBy); err != nil {
			return nil, err
		}
	}
	if err := tx.Commit(ctx); err != nil {
		return nil, err
	}
	return r.GetEpic(ctx, id)
}

func (r *Repo) GetEpic(ctx context.Context, id int) (*domain.Epic, error) {
	e := &domain.Epic{}
	err := scanEpic(r.db.QueryRow(ctx, `SELECT `+epicCols+` FROM epics e WHERE e.id = $1`, id), e)
	if err == pgx.ErrNoRows {
		return nil, fmt.Errorf("epic %d not found", id)
	}
	return e, err
}

func (r *Repo) ListEpics(ctx context.Context, projectID int) ([]domain.Epic, error) {
	rows, err := r.db.Query(ctx, `SELECT `+epicCols+` FROM epics e WHERE e.project_id = $1 ORDER BY e.id`, projectID)
	if err != nil {
		return nil, err
	}
	return collect(rows, scanEpic)
}

// ---- Stories ----

// CreateStory inserts the story and makes its creator the first owner.
func (r *Repo) CreateStory(ctx context.Context, req domain.CreateStoryRequest) (*domain.Story, error) {
	tx, err := r.db.Begin(ctx)
	if err != nil {
		return nil, err
	}
	defer tx.Rollback(ctx) //nolint:errcheck
	var id int
	if err := tx.QueryRow(ctx,
		`INSERT INTO stories (project_id, epic_id, name, description, acceptance_criteria, priority, created_by, metadata)
		 VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING id`,
		req.ProjectID, req.EpicID, req.Name, req.Description, req.AcceptanceCriteria, req.Priority, req.CreatedBy, metaOrEmpty(req.Metadata),
	).Scan(&id); err != nil {
		return nil, err
	}
	if req.CreatedBy != nil {
		if _, err := tx.Exec(ctx, `INSERT INTO story_owners (story_id, user_id) VALUES ($1, $2) ON CONFLICT DO NOTHING`, id, *req.CreatedBy); err != nil {
			return nil, err
		}
	}
	if err := tx.Commit(ctx); err != nil {
		return nil, err
	}
	return r.GetStory(ctx, id)
}

func (r *Repo) GetStory(ctx context.Context, id int) (*domain.Story, error) {
	st := &domain.Story{}
	err := scanStory(r.db.QueryRow(ctx, `SELECT `+storyCols+` FROM stories s WHERE s.id = $1`, id), st)
	if err == pgx.ErrNoRows {
		return nil, fmt.Errorf("story %d not found", id)
	}
	return st, err
}

func (r *Repo) ListStories(ctx context.Context, epicID int) ([]domain.Story, error) {
	rows, err := r.db.Query(ctx, `SELECT `+storyCols+` FROM stories s WHERE s.epic_id = $1 ORDER BY s.id`, epicID)
	if err != nil {
		return nil, err
	}
	return collect(rows, scanStory)
}

// ---- Tasks ----

func (r *Repo) CreateTask(ctx context.Context, req domain.CreateTaskRequest) (*domain.Task, error) {
	t := &domain.Task{}
	err := scanTask(r.db.QueryRow(ctx,
		`INSERT INTO tasks (project_id, epic_id, story_id, name, description, acceptance_criteria, priority, assigned_to, start_at, created_by, owner_user_id, metadata,
		                    performer, human_reason, ready_at, planned_at, decide_by)
		 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, NOW(), clock_timestamp(), $15)
		 RETURNING `+taskCols,
		req.ProjectID, req.EpicID, req.StoryID, req.Name, req.Description, req.AcceptanceCriteria, req.Priority, req.AssignedTo, req.StartAt,
		req.CreatedBy, req.OwnerUserID, metaOrEmpty(req.Metadata), performerOrAgent(req.Performer), req.HumanReason, req.DecideBy,
	), t)
	if err != nil {
		// Two merge steps created at once for the same ticket: the loser of
		// idx_tasks_merge_for_open says so plainly (AMP #3009). The service
		// checks first (checkMergeFor), but the check and this insert aren't
		// one statement, so the index is what makes concurrent planning safe.
		if isUniqueViolation(err) {
			if forID, perr := domain.ParseMergeFor(req.Metadata[domain.MetaMergeFor]); perr == nil && forID != 0 && req.Performer == domain.PerformerHuman {
				return nil, conflictf("ticket %d's merge is already tracked by another step (%s); one step per merge",
					forID, uniqueConflictDetail(ctx, r, forID, 0))
			}
			return nil, conflictf("a change was made at the same time as this one; re-read the plan and try again")
		}
		return nil, err
	}

	// Store dependencies.
	for _, depID := range req.DependencyIDs {
		if _, err := r.db.Exec(ctx,
			`INSERT INTO task_dependencies (task_id, depends_on) VALUES ($1, $2) ON CONFLICT DO NOTHING`,
			t.ID, depID,
		); err != nil {
			return nil, fmt.Errorf("insert dependency %d→%d: %w", t.ID, depID, err)
		}
	}
	t.DependencyIDs = req.DependencyIDs

	return t, nil
}

func (r *Repo) GetTask(ctx context.Context, id int) (*domain.Task, error) {
	t := &domain.Task{}
	err := scanTask(r.db.QueryRow(ctx, `SELECT `+taskCols+` FROM tasks WHERE id = $1`, id), t)
	if err == pgx.ErrNoRows {
		return nil, fmt.Errorf("task %d not found", id)
	}
	if err != nil {
		return nil, err
	}
	if t.DependencyIDs, err = r.getTaskDeps(ctx, id); err != nil {
		return t, err
	}
	return t, r.markDecisionDocs(ctx, []*domain.Task{t})
}

func (r *Repo) ListTasks(ctx context.Context, projectID int, state string) ([]domain.Task, error) {
	query := `SELECT ` + taskCols + ` FROM tasks WHERE project_id = $1`
	args := []interface{}{projectID}
	if state != "" {
		query += ` AND state = $2`
		args = append(args, state)
	}
	query += ` ORDER BY id`

	rows, err := r.db.Query(ctx, query, args...)
	if err != nil {
		return nil, err
	}
	out, err := collect(rows, scanTask)
	if err != nil {
		return nil, err
	}

	// Load deps for all tasks in one query.
	if len(out) > 0 {
		depMap, err := r.getTaskDepsForProject(ctx, projectID)
		if err != nil {
			return nil, err
		}
		for i := range out {
			out[i].DependencyIDs = depMap[out[i].ID]
		}
	}
	return out, r.markDecisionDocsIn(ctx, out)
}

// ListTasksByStory returns all tasks for a story. Used by StoryActor on startup.
func (r *Repo) ListTasksByStory(ctx context.Context, storyID int) ([]domain.Task, error) {
	rows, err := r.db.Query(ctx, `SELECT `+taskCols+` FROM tasks WHERE story_id = $1 ORDER BY id`, storyID)
	if err != nil {
		return nil, err
	}
	out, err := collect(rows, scanTask)
	if err != nil {
		return nil, err
	}
	for i := range out {
		deps, err := r.getTaskDeps(ctx, out[i].ID)
		if err != nil {
			return nil, err
		}
		out[i].DependencyIDs = deps
	}
	return out, r.markDecisionDocsIn(ctx, out)
}

// ListTaskIDsByEpic returns a map[task_id]story_id for all tasks in an epic.
// Used by EpicActor on startup to build its task routing index.
func (r *Repo) ListTaskIDsByEpic(ctx context.Context, epicID int) (map[int]int, error) {
	rows, err := r.db.Query(ctx,
		`SELECT id, story_id FROM tasks WHERE epic_id = $1`, epicID)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	out := make(map[int]int)
	for rows.Next() {
		var taskID, storyID int
		if err := rows.Scan(&taskID, &storyID); err != nil {
			return nil, err
		}
		out[taskID] = storyID
	}
	return out, rows.Err()
}

// ListTaskIDsByProject returns a map[task_id]epic_id for all tasks in a project.
// Used by ProjectActor on startup to build its routing index cheaply.
func (r *Repo) ListTaskIDsByProject(ctx context.Context, projectID int) (map[int]int, error) {
	rows, err := r.db.Query(ctx,
		`SELECT id, epic_id FROM tasks WHERE project_id = $1`, projectID)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	out := make(map[int]int)
	for rows.Next() {
		var taskID, epicID int
		if err := rows.Scan(&taskID, &epicID); err != nil {
			return nil, err
		}
		out[taskID] = epicID
	}
	return out, rows.Err()
}

// SetEpicState updates the state of an epic. Called by EpicActor on rollup.
func (r *Repo) SetEpicState(ctx context.Context, epicID int, state domain.EpicState) error {
	_, err := r.db.Exec(ctx,
		`UPDATE epics SET state = $1, updated_at = NOW() WHERE id = $2`,
		state, epicID,
	)
	return err
}

// SetStoryState updates the state of a story. Called by StoryActor on rollup.
func (r *Repo) SetStoryState(ctx context.Context, storyID int, state domain.StoryState) error {
	_, err := r.db.Exec(ctx,
		`UPDATE stories SET state = $1, updated_at = NOW() WHERE id = $2`,
		state, storyID,
	)
	return err
}

// ResetProject deletes all epics, stories, and tasks for a project but keeps
// the project record itself. Useful for replanning from scratch.
// Cascades: epics → stories → tasks (via FK ON DELETE CASCADE).
func (r *Repo) ResetProject(ctx context.Context, projectID int) error {
	_, err := r.db.Exec(ctx, `DELETE FROM epics WHERE project_id = $1`, projectID)
	return err
}

// DeleteTask removes a single task and its dependencies/comments/activity log.
func (r *Repo) DeleteTask(ctx context.Context, taskID int) error {
	_, err := r.db.Exec(ctx, `DELETE FROM tasks WHERE id = $1`, taskID)
	return err
}

// DeleteEpic removes an epic and cascades to all its stories and tasks.
func (r *Repo) DeleteEpic(ctx context.Context, epicID int) error {
	_, err := r.db.Exec(ctx, `DELETE FROM epics WHERE id = $1`, epicID)
	return err
}

// ListStoriesByProject returns all stories for a project across all epics.
func (r *Repo) ListStoriesByProject(ctx context.Context, projectID int) ([]domain.Story, error) {
	rows, err := r.db.Query(ctx, `SELECT `+storyCols+` FROM stories s WHERE s.project_id = $1 ORDER BY s.epic_id, s.id`, projectID)
	if err != nil {
		return nil, err
	}
	return collect(rows, scanStory)
}

// SetTaskState records a task's state. completed_at is stamped when the
// task completes (kept if it already was) and cleared when it leaves
// completed, so reports read it from the database, not actor memory.
//
// Any state change ends a question's options (block_question, #130): a block
// with options sets them again right after (SetTaskQuestion).
func (r *Repo) SetTaskState(ctx context.Context, taskID int, state domain.TaskState, blockReason string) error {
	_, err := r.db.Exec(ctx,
		`UPDATE tasks SET state = $1, block_reason = $2, block_question = NULL, updated_at = NOW(),
		   completed_at = CASE WHEN $1 = 'completed' THEN COALESCE(completed_at, NOW()) END,
		   ready_at = CASE WHEN $1 = 'backlog' AND state <> 'backlog' THEN NOW() ELSE ready_at END
		 WHERE id = $3`,
		state, blockReason, taskID,
	)
	return err
}

// BlockTask blocks a ticket on a question: its state, the question
// (block_reason) and the question's options (#130; nil for none) in one
// statement, so a block never lands without the options it was given.
func (r *Repo) BlockTask(ctx context.Context, taskID int, reason string, q *domain.Question) error {
	_, err := r.db.Exec(ctx,
		`UPDATE tasks SET state = 'blocked', block_reason = $1, block_question = $2, updated_at = NOW(), completed_at = NULL
		 WHERE id = $3`,
		reason, q, taskID,
	)
	return err
}

// SetTaskQuestion records (or with nil clears) the options of a ticket's
// open question (#130).
func (r *Repo) SetTaskQuestion(ctx context.Context, taskID int, q *domain.Question) error {
	_, err := r.db.Exec(ctx, `UPDATE tasks SET block_question = $1 WHERE id = $2`, q, taskID)
	return err
}

func performerOrAgent(p string) string {
	if p == "" {
		return domain.PerformerAgent
	}
	return p
}

func (r *Repo) SetTaskAgent(ctx context.Context, taskID int, agentID string, dispatchedAt *time.Time) error {
	_, err := r.db.Exec(ctx,
		`UPDATE tasks SET agent_id = $1, dispatched_at = $2, updated_at = NOW() WHERE id = $3`,
		agentID, dispatchedAt, taskID,
	)
	return err
}

// SetTaskOwner sets (or, with nil, clears) a ticket's single owner. With
// dropApproval it also clears the ticket's plan approval in the same
// statement (an owner change a Member made away from the person it was
// approved for, AMP #2218).
func (r *Repo) SetTaskOwner(ctx context.Context, taskID int, ownerUserID *int, dropApproval bool) error {
	_, err := r.db.Exec(ctx,
		`UPDATE tasks SET owner_user_id = $1, updated_at = NOW(),
		        approved_at  = CASE WHEN $3 THEN NULL ELSE approved_at END,
		        approved_by  = CASE WHEN $3 THEN NULL ELSE approved_by END,
		        approved_for = CASE WHEN $3 THEN NULL ELSE approved_for END
		 WHERE id = $2`,
		ownerUserID, taskID, dropApproval,
	)
	return err
}

func (r *Repo) SetTaskStartAt(ctx context.Context, taskID int, startAt *time.Time) error {
	_, err := r.db.Exec(ctx,
		`UPDATE tasks SET start_at = $1, updated_at = NOW() WHERE id = $2`,
		startAt, taskID,
	)
	return err
}

func (r *Repo) UpdateTask(ctx context.Context, req domain.UpdateTaskRequest) error {
	_, err := r.UpdateTaskPlanned(ctx, req)
	return err
}

// UpdateTaskPlanned is UpdateTask returning the ticket's planned_at after
// the change (moved to now when its name, description, or acceptance
// criteria changed).
func (r *Repo) UpdateTaskPlanned(ctx context.Context, req domain.UpdateTaskRequest) (time.Time, error) {
	// Empty = keep; fields named in req.Clear are blanked.
	clr := func(f string) bool { return slices.Contains(req.Clear, f) }
	query := `UPDATE tasks SET
	   name                = CASE WHEN $1 != '' THEN $1 ELSE name END,
	   description         = CASE WHEN $7 THEN '' WHEN $2 != '' THEN $2 ELSE description END,
	   acceptance_criteria = CASE WHEN $8 THEN '' WHEN $3 != '' THEN $3 ELSE acceptance_criteria END,
	   assigned_to         = CASE WHEN $9 THEN '' WHEN $4 != '' THEN $4 ELSE assigned_to END,
	   agent_id            = CASE WHEN $10 THEN '' WHEN $5 != '' THEN $5 ELSE agent_id END,
	   priority            = CASE WHEN $6 != '' THEN $6 ELSE priority END,
	   updated_at          = NOW()`
	// A change to what the ticket is (name, description, acceptance
	// criteria) re-plans it: the last plan approval no longer covers it.
	// clock_timestamp(), not NOW(): NOW() is the transaction's start, which a
	// long transaction could hold from before an approval it commits after.
	query += `,
	   planned_at = CASE WHEN ($1 != '' AND $1 IS DISTINCT FROM name)
	                       OR ($7 AND description != '') OR ($2 != '' AND $2 IS DISTINCT FROM description)
	                       OR ($8 AND acceptance_criteria != '') OR ($3 != '' AND $3 IS DISTINCT FROM acceptance_criteria)
	                     THEN clock_timestamp() ELSE planned_at END`

	args := []interface{}{req.Name, req.Description, req.AcceptanceCriteria, req.AssignedTo, req.AgentID, req.Priority,
		clr("description"), clr("acceptance_criteria"), clr("assigned_to"), clr("agent_id")}

	if req.StartAt != nil {
		args = append(args, req.StartAt)
		query += `, start_at = $` + fmt.Sprint(len(args))
	}
	if req.Performer != "" {
		args = append(args, req.Performer, req.HumanReason)
		query += fmt.Sprintf(`, performer = $%d, human_reason = $%d`, len(args)-1, len(args))
	} else if req.HumanReason != "" || clr("human_reason") {
		args = append(args, req.HumanReason)
		query += fmt.Sprintf(`, human_reason = $%d`, len(args))
	}
	// A new (or cleared) decide-by date is a new deadline: the escalation
	// sweep may act on it once more (#146). Re-sending the same date keeps
	// the escalation mark, so a save without an edit doesn't re-arm it.
	if req.DecideBy != nil || clr("decide_by") {
		var at *time.Time
		if !clr("decide_by") {
			at = req.DecideBy
		}
		args = append(args, at)
		n := len(args)
		query += fmt.Sprintf(`, decide_by = $%d::timestamptz, decide_by_escalated_at = CASE WHEN decide_by IS DISTINCT FROM $%d::timestamptz THEN NULL ELSE decide_by_escalated_at END`, n, n)
	}

	query += ` WHERE id = $` + fmt.Sprint(len(args)+1) + ` RETURNING planned_at`
	args = append(args, req.TaskID)

	var planned time.Time
	err := r.db.QueryRow(ctx, query, args...).Scan(&planned)
	if err == pgx.ErrNoRows {
		return planned, fmt.Errorf("task %d not found", req.TaskID)
	}
	return planned, err
}

// UpdateEpic updates an epic's mutable fields. Empty string = keep existing
// value; fields named in req.Clear are blanked.
func (r *Repo) UpdateEpic(ctx context.Context, req domain.UpdateEpicRequest) error {
	_, err := r.db.Exec(ctx,
		`UPDATE epics SET
		   name        = CASE WHEN $1 != '' THEN $1 ELSE name END,
		   description = CASE WHEN $5 THEN '' WHEN $2 != '' THEN $2 ELSE description END,
		   priority    = CASE WHEN $3 != '' THEN $3 ELSE priority END,
		   updated_at  = NOW()
		 WHERE id = $4`,
		req.Name, req.Description, req.Priority, req.EpicID, slices.Contains(req.Clear, "description"),
	)
	return err
}

// UpdateStory updates a story's mutable fields. Empty string = keep existing
// value; fields named in req.Clear are blanked.
func (r *Repo) UpdateStory(ctx context.Context, req domain.UpdateStoryRequest) error {
	_, err := r.db.Exec(ctx,
		`UPDATE stories SET
		   name                = CASE WHEN $1 != '' THEN $1 ELSE name END,
		   description         = CASE WHEN $6 THEN '' WHEN $2 != '' THEN $2 ELSE description END,
		   acceptance_criteria = CASE WHEN $7 THEN '' WHEN $3 != '' THEN $3 ELSE acceptance_criteria END,
		   priority            = CASE WHEN $4 != '' THEN $4 ELSE priority END,
		   updated_at          = NOW()
		 WHERE id = $5`,
		req.Name, req.Description, req.AcceptanceCriteria, req.Priority, req.StoryID,
		slices.Contains(req.Clear, "description"), slices.Contains(req.Clear, "acceptance_criteria"),
	)
	return err
}

// DeleteStory removes a story. Tasks cascade via FK ON DELETE CASCADE.
func (r *Repo) DeleteStory(ctx context.Context, storyID int) error {
	_, err := r.db.Exec(ctx, `DELETE FROM stories WHERE id = $1`, storyID)
	return err
}

// ---- Comments ----

func (r *Repo) AddComment(ctx context.Context, req domain.AddCommentRequest) (*domain.Comment, error) {
	c := &domain.Comment{}
	author := req.Author
	if author == "" {
		author = "agent"
	}
	err := r.db.QueryRow(ctx,
		`INSERT INTO comments (task_id, body, author, author_user_id) VALUES ($1, $2, $3, $4)
		 RETURNING id, task_id, body, author, author_user_id, created_at`,
		req.TaskID, req.Body, author, req.AuthorUserID,
	).Scan(&c.ID, &c.TaskID, &c.Body, &c.Author, &c.AuthorUserID, &c.CreatedAt)
	return c, err
}

func (r *Repo) GetComments(ctx context.Context, taskID int) ([]domain.Comment, error) {
	rows, err := r.db.Query(ctx,
		`SELECT id, task_id, body, author, author_user_id, created_at
		 FROM comments WHERE task_id = $1 ORDER BY created_at`, taskID)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	out := make([]domain.Comment, 0)
	for rows.Next() {
		var c domain.Comment
		if err := rows.Scan(&c.ID, &c.TaskID, &c.Body, &c.Author, &c.AuthorUserID, &c.CreatedAt); err != nil {
			return nil, err
		}
		out = append(out, c)
	}
	return out, rows.Err()
}

// ---- Activity log ----

// LogActivity appends one immutable entry to the activity log.
// Called by the actor after every state change and comment.
func (r *Repo) LogActivity(ctx context.Context, entry domain.ActivityLog) error {
	_, err := r.db.Exec(ctx,
		`INSERT INTO activity_log (task_id, project_id, actor, action, from_state, to_state, detail, actor_user_id)
		 VALUES ($1, $2, $3, $4, $5, $6, $7, $8)`,
		entry.TaskID, entry.ProjectID, entry.Actor,
		entry.Action, entry.FromState, entry.ToState, entry.Detail, entry.ActorUserID,
	)
	return err
}

// GetTicketHistory returns the full activity log for a task ordered oldest first.
// This is the complete story of a ticket: who did what and when.
func (r *Repo) GetTicketHistory(ctx context.Context, taskID int) ([]domain.ActivityLog, error) {
	rows, err := r.db.Query(ctx,
		`SELECT id, task_id, project_id, actor, action, from_state, to_state, detail, actor_user_id, created_at
		 FROM activity_log WHERE task_id = $1 ORDER BY created_at ASC, id ASC`, taskID)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	out := make([]domain.ActivityLog, 0)
	for rows.Next() {
		var e domain.ActivityLog
		if err := rows.Scan(
			&e.ID, &e.TaskID, &e.ProjectID,
			&e.Actor, &e.Action, &e.FromState, &e.ToState, &e.Detail,
			&e.ActorUserID, &e.CreatedAt,
		); err != nil {
			return nil, err
		}
		out = append(out, e)
	}
	return out, rows.Err()
}

// maxProjectActivity is the most rows one GetProjectActivity call returns when
// the caller asks for a limit.
const maxProjectActivity = 500

// projectActivityLimit is the LIMIT GetProjectActivity applies for a requested
// limit: 0 (no LIMIT) for limit <= 0, otherwise limit clamped to
// maxProjectActivity.
func projectActivityLimit(limit int) int {
	if limit <= 0 {
		return 0
	}
	return min(limit, maxProjectActivity)
}

// GetProjectActivity returns a project's activity log, newest first
// (created_at DESC, id DESC). since and until optionally bound created_at for
// the report dashboard. limit <= 0 returns every matching row; limit > 0
// returns at most the newest min(limit, 500).
func (r *Repo) GetProjectActivity(ctx context.Context, projectID int, since, until string, limit int) ([]domain.ActivityLog, error) {
	q := `SELECT id, task_id, project_id, actor, action, from_state, to_state, detail, actor_user_id, created_at
	      FROM activity_log WHERE project_id = $1`
	args := []interface{}{projectID}
	if since != "" {
		args = append(args, since)
		q += fmt.Sprintf(` AND created_at >= $%d`, len(args))
	}
	if until != "" {
		args = append(args, until)
		q += fmt.Sprintf(` AND created_at <= $%d`, len(args))
	}
	q += ` ORDER BY created_at DESC, id DESC`
	if n := projectActivityLimit(limit); n > 0 {
		args = append(args, n)
		q += fmt.Sprintf(` LIMIT $%d`, len(args))
	}

	rows, err := r.db.Query(ctx, q, args...)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	out := make([]domain.ActivityLog, 0)
	for rows.Next() {
		var e domain.ActivityLog
		if err := rows.Scan(
			&e.ID, &e.TaskID, &e.ProjectID,
			&e.Actor, &e.Action, &e.FromState, &e.ToState, &e.Detail,
			&e.ActorUserID, &e.CreatedAt,
		); err != nil {
			return nil, err
		}
		out = append(out, e)
	}
	return out, rows.Err()
}

// ---- Helpers ----

func (r *Repo) getTaskDeps(ctx context.Context, taskID int) ([]int, error) {
	rows, err := r.db.Query(ctx,
		`SELECT depends_on FROM task_dependencies WHERE task_id = $1`, taskID)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var deps []int
	for rows.Next() {
		var d int
		if err := rows.Scan(&d); err != nil {
			return nil, err
		}
		deps = append(deps, d)
	}
	return deps, rows.Err()
}

func (r *Repo) getTaskDepsForProject(ctx context.Context, projectID int) (map[int][]int, error) {
	rows, err := r.db.Query(ctx,
		`SELECT td.task_id, td.depends_on
		 FROM task_dependencies td
		 JOIN tasks t ON t.id = td.task_id
		 WHERE t.project_id = $1`, projectID)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	out := make(map[int][]int)
	for rows.Next() {
		var taskID, depID int
		if err := rows.Scan(&taskID, &depID); err != nil {
			return nil, err
		}
		out[taskID] = append(out[taskID], depID)
	}
	return out, rows.Err()
}

// ---- Export ----

// ImportBundle creates a new project with all epics, stories, and tasks from a bundle.
// All inserts happen in a single transaction. If any step fails, the entire transaction rolls back.
// ID remapping is handled: old IDs from the bundle are mapped to new auto-increment IDs.
// Task dependencies are remapped after all tasks are created.
// All imported tasks start in 'backlog' state (fresh start, ignoring original state).
//
// home places the new project (org, owner team, importer). Ownership and
// attribution in the bundle refer to another database's users, so they are
// not carried over: the importer becomes creator of everything and owner of
// the epics and stories, and every ticket starts unassigned.
func (r *Repo) ImportBundle(ctx context.Context, bundle domain.ExportBundle, newCode, newName string, home domain.CreateProjectRequest) (*domain.Project, error) {
	// Start a transaction
	tx, err := r.db.Begin(ctx)
	if err != nil {
		return nil, fmt.Errorf("begin transaction: %w", err)
	}
	defer tx.Rollback(ctx)

	// Determine project code and name
	projectCode := newCode
	projectName := newName
	if projectCode == "" {
		projectCode = bundle.Project.Code
	}
	if projectName == "" {
		projectName = bundle.Project.Name
	}

	// 1. Create the new project
	newProject := &domain.Project{}
	err = scanProject(tx.QueryRow(ctx,
		`INSERT INTO projects (name, code, description, org_id, created_by, metadata)
		 VALUES ($1, $2, $3, $4, $5, $6)
		 RETURNING `+projectCols,
		projectName, projectCode, bundle.Project.Description, home.OrgID, home.CreatedBy, importedMeta(bundle.Project.Metadata),
	), newProject)
	if isUniqueViolation(err) {
		return nil, conflictf("project code %q already exists", projectCode)
	}
	if err != nil {
		return nil, fmt.Errorf("create project: %w", err)
	}
	if home.TeamID != nil {
		if _, err := tx.Exec(ctx, `INSERT INTO project_teams (project_id, team_id, role) VALUES ($1, $2, 'owner')`, newProject.ID, *home.TeamID); err != nil {
			return nil, fmt.Errorf("link owner team: %w", err)
		}
	}

	// 2. Create all epics and build oldEpicID → newEpicID map
	epicIDMap := make(map[int]int)
	for _, oldEpic := range bundle.Epics {
		newEpic := &domain.Epic{}
		err = tx.QueryRow(ctx,
			`INSERT INTO epics (project_id, name, description, priority, created_by, metadata)
			 VALUES ($1, $2, $3, $4, $5, $6)
			 RETURNING id, project_id, name, description, state, priority, created_at, updated_at`,
			newProject.ID, oldEpic.Name, oldEpic.Description, oldEpic.Priority, home.CreatedBy, importedMeta(oldEpic.Metadata),
		).Scan(&newEpic.ID, &newEpic.ProjectID, &newEpic.Name, &newEpic.Description, &newEpic.State, &newEpic.Priority, &newEpic.CreatedAt, &newEpic.UpdatedAt)
		if err != nil {
			return nil, fmt.Errorf("create epic: %w", err)
		}
		if home.CreatedBy != nil {
			if _, err := tx.Exec(ctx, `INSERT INTO epic_owners (epic_id, user_id) VALUES ($1, $2)`, newEpic.ID, *home.CreatedBy); err != nil {
				return nil, fmt.Errorf("epic owner: %w", err)
			}
		}
		epicIDMap[oldEpic.ID] = newEpic.ID
	}

	// 3. Create all stories and build oldStoryID → newStoryID map
	storyIDMap := make(map[int]int)
	for _, oldStory := range bundle.Stories {
		// Remap epic_id via the epic map
		newEpicID := epicIDMap[oldStory.EpicID]
		newStory := &domain.Story{}
		err = tx.QueryRow(ctx,
			`INSERT INTO stories (project_id, epic_id, name, description, acceptance_criteria, priority, created_by, metadata)
			 VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
			 RETURNING id, project_id, epic_id, name, description, acceptance_criteria, state, priority, created_at, updated_at`,
			newProject.ID, newEpicID, oldStory.Name, oldStory.Description, oldStory.AcceptanceCriteria, oldStory.Priority, home.CreatedBy, importedMeta(oldStory.Metadata),
		).Scan(&newStory.ID, &newStory.ProjectID, &newStory.EpicID, &newStory.Name, &newStory.Description, &newStory.AcceptanceCriteria, &newStory.State, &newStory.Priority, &newStory.CreatedAt, &newStory.UpdatedAt)
		if err != nil {
			return nil, fmt.Errorf("create story: %w", err)
		}
		if home.CreatedBy != nil {
			if _, err := tx.Exec(ctx, `INSERT INTO story_owners (story_id, user_id) VALUES ($1, $2)`, newStory.ID, *home.CreatedBy); err != nil {
				return nil, fmt.Errorf("story owner: %w", err)
			}
		}
		storyIDMap[oldStory.ID] = newStory.ID
	}

	// 4. Create all tasks and build oldTaskID → newTaskID map
	taskIDMap := make(map[int]int)
	for _, oldExportTask := range bundle.Tasks {
		oldTask := oldExportTask.Task
		// Remap epic_id and story_id via the maps
		newEpicID := epicIDMap[oldTask.EpicID]
		newStoryID := storyIDMap[oldTask.StoryID]
		// All imported tasks start in 'backlog' state (fresh start)
		newTask := &domain.Task{}
		err = tx.QueryRow(ctx,
			`INSERT INTO tasks (project_id, epic_id, story_id, name, description, acceptance_criteria, priority, assigned_to, created_by, metadata)
			 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
			 RETURNING id, project_id, epic_id, story_id, name, description, acceptance_criteria, state, priority,
			           assigned_to, agent_id, dispatched_at, completed_at, block_reason, created_at, updated_at`,
			newProject.ID, newEpicID, newStoryID, oldTask.Name, oldTask.Description, oldTask.AcceptanceCriteria, oldTask.Priority, oldTask.AssignedTo, home.CreatedBy, importedMeta(oldTask.Metadata),
		).Scan(
			&newTask.ID, &newTask.ProjectID, &newTask.EpicID, &newTask.StoryID,
			&newTask.Name, &newTask.Description, &newTask.AcceptanceCriteria,
			&newTask.State, &newTask.Priority,
			&newTask.AssignedTo, &newTask.AgentID, &newTask.DispatchedAt, &newTask.CompletedAt, &newTask.BlockReason,
			&newTask.CreatedAt, &newTask.UpdatedAt,
		)
		if err != nil {
			return nil, fmt.Errorf("create task: %w", err)
		}
		taskIDMap[oldTask.ID] = newTask.ID
	}

	// 5. Insert task dependencies with remapped IDs
	for _, oldExportTask := range bundle.Tasks {
		oldTaskID := oldExportTask.Task.ID
		newTaskID := taskIDMap[oldTaskID]
		// Remap all dependency IDs
		for _, oldDepID := range oldExportTask.DependencyIDs {
			newDepID := taskIDMap[oldDepID]
			_, err := tx.Exec(ctx,
				`INSERT INTO task_dependencies (task_id, depends_on) VALUES ($1, $2) ON CONFLICT DO NOTHING`,
				newTaskID, newDepID,
			)
			if err != nil {
				return nil, fmt.Errorf("insert dependency %d→%d: %w", newTaskID, newDepID, err)
			}
		}
	}

	// Commit the transaction
	if err := tx.Commit(ctx); err != nil {
		return nil, fmt.Errorf("commit transaction: %w", err)
	}

	return newProject, nil
}

// BuildExportBundle loads all project data needed for export/import.
// It returns a self-contained bundle with the project, all epics, stories, and tasks.
// KB docs are fetched separately by the handler.
func (r *Repo) BuildExportBundle(ctx context.Context, projectID int) (*domain.ExportBundle, error) {
	// Load the project record
	project, err := r.GetProject(ctx, projectID)
	if err != nil {
		return nil, fmt.Errorf("get project: %w", err)
	}

	// Load all epics for the project
	epics, err := r.ListEpics(ctx, projectID)
	if err != nil {
		return nil, fmt.Errorf("list epics: %w", err)
	}

	// Load all stories for the project
	stories, err := r.ListStoriesByProject(ctx, projectID)
	if err != nil {
		return nil, fmt.Errorf("list stories: %w", err)
	}

	// Load all tasks for the project (no state filter)
	tasks, err := r.ListTasks(ctx, projectID, "")
	if err != nil {
		return nil, fmt.Errorf("list tasks: %w", err)
	}

	// Convert tasks to ExportTask format (DependencyIDs already populated by ListTasks)
	exportTasks := make([]domain.ExportTask, len(tasks))
	for i, t := range tasks {
		exportTasks[i] = domain.ExportTask{
			Task:          t,
			DependencyIDs: t.DependencyIDs,
		}
	}

	bundle := &domain.ExportBundle{
		Version:    "1",
		ExportedAt: time.Now(),
		Project:    *project,
		Epics:      epics,
		Stories:    stories,
		Tasks:      exportTasks,
		KBDocs:     []domain.ExportKBDoc{}, // KB docs are fetched separately by the handler
	}

	return bundle, nil
}

// ---- Metadata ----

// metaOrEmpty stores nil metadata as an empty object.
func metaOrEmpty(m domain.Metadata) domain.Metadata {
	if m == nil {
		return domain.Metadata{}
	}
	return m
}

func removeOrEmpty(keys []string) []string {
	if keys == nil {
		return []string{}
	}
	return keys
}

// importedMeta keeps the valid part of metadata from an export bundle; a
// bundle from an older build has none.
func importedMeta(m domain.Metadata) domain.Metadata {
	clean, err := m.Clean()
	if err != nil {
		return domain.Metadata{}
	}
	return clean
}

// metadataTables are the tables with a metadata column, by item kind.
var metadataTables = map[string]string{"project": "projects", "epic": "epics", "story": "stories", "task": "tasks"}

// MergeMetadata applies a patch to an item's metadata (kind: project, epic,
// story, or task) and returns the result.
func (r *Repo) MergeMetadata(ctx context.Context, kind string, id int, patch domain.MetadataPatch) (domain.Metadata, error) {
	table, ok := metadataTables[kind]
	if !ok {
		return nil, fmt.Errorf("metadata: unknown item kind %q", kind)
	}
	set, remove, err := patch.Split()
	if err != nil {
		return nil, err
	}
	var out domain.Metadata
	err = r.db.QueryRow(ctx,
		`UPDATE `+table+` SET metadata = (metadata || $1::jsonb) - $2::text[], updated_at = NOW()
		 WHERE id = $3 RETURNING metadata`, set, removeOrEmpty(remove), id).Scan(&out)
	if err == pgx.ErrNoRows {
		return nil, fmt.Errorf("%s %d: %w", kind, id, ErrNotFound)
	}
	if err != nil && kind == "task" && isUniqueViolation(err) {
		// Two open steps can't track one merge (idx_tasks_merge_for_open, AMP
		// #3009). The service checks this before writing, but two linkers can
		// pass that check at the same instant; this is the write that lost, so
		// it is reported as the duplicate it is rather than as a bare SQL error.
		if forID, perr := domain.ParseMergeFor(set[domain.MetaMergeFor]); perr == nil && forID != 0 {
			return nil, conflictf("ticket %d can't track ticket %d's merge: another step already does (%s); one step per merge",
				id, forID, uniqueConflictDetail(ctx, r, forID, id))
		}
		return nil, conflictf("task %d: that change conflicts with another one made at the same time; re-read the ticket and try again", id)
	}
	return out, err
}

// uniqueConflictDetail names the other step tracking ticketID's merge, for the
// conflict message when two linkers raced. Best effort: an empty string just
// drops the detail.
func uniqueConflictDetail(ctx context.Context, r *Repo, tracks, except int) string {
	var other int
	if err := r.db.QueryRow(ctx, `SELECT id FROM tasks WHERE performer = '`+domain.PerformerHuman+`'
		AND state <> 'completed' AND `+mergeForSQL+` = $1 AND id <> $2 ORDER BY id LIMIT 1`, tracks, except).Scan(&other); err != nil {
		return "it was taken by a step created at the same moment"
	}
	return fmt.Sprintf("ticket %d has it", other)
}

// InheritedMetadata returns what an item inherits: for an epic its
// project's metadata, for a story the project's and epic's, for a task the
// project's, epic's, and story's (later wins). A project inherits nothing.
func (r *Repo) InheritedMetadata(ctx context.Context, kind string, id int) (domain.Metadata, error) {
	var q string
	switch kind {
	case "project":
		return domain.Metadata{}, nil
	case "epic":
		q = `SELECT p.metadata FROM epics e JOIN projects p ON p.id = e.project_id WHERE e.id = $1`
	case "story":
		q = `SELECT p.metadata || e.metadata FROM stories s
		     JOIN epics e ON e.id = s.epic_id JOIN projects p ON p.id = s.project_id WHERE s.id = $1`
	case "task":
		q = `SELECT p.metadata || e.metadata || s.metadata FROM tasks t
		     JOIN stories s ON s.id = t.story_id JOIN epics e ON e.id = t.epic_id
		     JOIN projects p ON p.id = t.project_id WHERE t.id = $1`
	default:
		return nil, fmt.Errorf("metadata: unknown item kind %q", kind)
	}
	var out domain.Metadata
	err := r.db.QueryRow(ctx, q, id).Scan(&out)
	if err == pgx.ErrNoRows {
		return nil, fmt.Errorf("%s %d: %w", kind, id, ErrNotFound)
	}
	return out, err
}

// MetadataMatch is an item found by its effective metadata.
type MetadataMatch struct {
	Kind      string          `json:"kind"`
	ID        int             `json:"id"`
	ProjectID int             `json:"project_id"`
	Name      string          `json:"name"`
	State     string          `json:"state"`
	Metadata  domain.Metadata `json:"effective_metadata"`
}

// FindByMetadata returns items of a kind whose effective metadata contains
// every key/value in match, in the given projects (nil means all), newest
// first, at most limit.
func (r *Repo) FindByMetadata(ctx context.Context, kind string, match domain.Metadata, projectIDs []int, limit int) ([]MetadataMatch, error) {
	var sel string
	switch kind {
	case "project":
		sel = `SELECT 'project', p.id, p.id, p.name, p.state, p.metadata AS eff, p.updated_at FROM projects p`
	case "epic":
		sel = `SELECT 'epic', e.id, e.project_id, e.name, e.state, p.metadata || e.metadata AS eff, e.updated_at
		       FROM epics e JOIN projects p ON p.id = e.project_id`
	case "story":
		sel = `SELECT 'story', s.id, s.project_id, s.name, s.state, p.metadata || e.metadata || s.metadata AS eff, s.updated_at
		       FROM stories s JOIN epics e ON e.id = s.epic_id JOIN projects p ON p.id = s.project_id`
	case "task":
		sel = `SELECT 'task', t.id, t.project_id, t.name, t.state, p.metadata || e.metadata || s.metadata || t.metadata AS eff, t.updated_at
		       FROM tasks t JOIN stories s ON s.id = t.story_id JOIN epics e ON e.id = t.epic_id JOIN projects p ON p.id = t.project_id`
	default:
		return nil, fmt.Errorf("kind must be project, epic, story, or task")
	}
	q := `SELECT kind, id, project_id, name, state, eff FROM (` + sel + `) x(kind, id, project_id, name, state, eff, updated_at)
	      WHERE eff @> $1::jsonb AND ($2::int[] IS NULL OR project_id = ANY($2))
	      ORDER BY updated_at DESC LIMIT $3`
	var ids any
	if projectIDs != nil {
		ids = projectIDs
	}
	rows, err := r.db.Query(ctx, q, match, ids, limit)
	if err != nil {
		return nil, err
	}
	return collect(rows, func(row rowScanner, m *MetadataMatch) error {
		return row.Scan(&m.Kind, &m.ID, &m.ProjectID, &m.Name, &m.State, &m.Metadata)
	})
}

// ApprovedSnapshot is a ticket as it was when last approved (migration
// 040): its name, description, acceptance criteria and dependency ids.
type ApprovedSnapshot struct {
	Name               string `json:"name"`
	Description        string `json:"description"`
	AcceptanceCriteria string `json:"acceptance_criteria"`
	DependencyIDs      []int  `json:"dependency_ids"`
}

// ApprovedSnapshots returns the stored approval snapshot of each of ids
// that has one. Tickets approved before migration 040 have none.
func (r *Repo) ApprovedSnapshots(ctx context.Context, ids []int) (map[int]ApprovedSnapshot, error) {
	out := map[int]ApprovedSnapshot{}
	if len(ids) == 0 {
		return out, nil
	}
	rows, err := r.db.Query(ctx, `SELECT id, approved_snapshot FROM tasks
		WHERE id = ANY($1) AND approved_snapshot IS NOT NULL`, ids)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	for rows.Next() {
		var id int
		var snap ApprovedSnapshot
		if err := rows.Scan(&id, &snap); err != nil {
			return nil, err
		}
		if snap.DependencyIDs == nil {
			snap.DependencyIDs = []int{}
		}
		out[id] = snap
	}
	return out, rows.Err()
}
