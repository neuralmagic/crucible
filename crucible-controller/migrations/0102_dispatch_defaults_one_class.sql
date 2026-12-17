-- 0102_dispatch_defaults_one_class.sql — playbooks are the only workload.
DELETE FROM dispatch_defaults WHERE workload_class <> 'playbook';
ALTER TABLE dispatch_defaults DROP CONSTRAINT dispatch_defaults_pkey;
ALTER TABLE dispatch_defaults DROP COLUMN workload_class;
ALTER TABLE dispatch_defaults ADD PRIMARY KEY (scope_kind, scope_ref, role);
