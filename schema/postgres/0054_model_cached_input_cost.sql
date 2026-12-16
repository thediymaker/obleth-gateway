-- Idempotent: safe to re-run.
-- Price of an input token the upstream read from its prompt cache, in USD.
-- Null bills cache reads at `input_cost_per_token`; zero makes them free.
alter table models add column if not exists cached_input_cost_per_token double precision;
