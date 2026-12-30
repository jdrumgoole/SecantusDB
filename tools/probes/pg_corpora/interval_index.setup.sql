# reference-version: 15
drop schema if exists ivx cascade
create schema ivx
create table ivx.t (i interval unique, n int)
insert into ivx.t select g * interval '1 hour', g from generate_series(1, 5000) g
analyze ivx.t
