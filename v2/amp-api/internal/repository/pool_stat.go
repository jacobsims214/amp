package repository

import "github.com/jackc/pgx/v5/pgxpool"

// PoolStat is a snapshot of the connection pool's counters, for the deep
// liveness probe (/health/deep, AMP #6150) to spot an exhausted pool.
func (r *Repo) PoolStat() *pgxpool.Stat { return r.db.Stat() }
