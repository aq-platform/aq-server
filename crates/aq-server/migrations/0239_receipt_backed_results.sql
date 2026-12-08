-- A delivery result may be backed by a central checkpoint rather than a node push.
-- task_ref is the publication destination. With a source receipt it need not
-- exist in central Git, and the receipt's handle retains the exact head.
ALTER TABLE delivery_pushed_results
    ADD COLUMN source_receipt_id UUID REFERENCES source_transfers(import_operation_id),
    ADD CONSTRAINT delivery_receipt_requires_head CHECK (source_receipt_id IS NULL OR head IS NOT NULL);

UPDATE meta SET value='239' WHERE key='state_format_version';
