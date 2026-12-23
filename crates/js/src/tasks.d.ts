export type TaskEvent = Event<DaslLink>;
export type TaskView = View<string>;
export type TaskGoal = Goal;
export type TaskState = State;
export type TaskCloseReason = Reason;

export interface TaskRecords {
  environment: Environment;
  startup: Startup;
  policy: Policy;
  sandbox: SandboxRoot;
  harness: Harness;
  spec: TaskSpec;
  task: TaskRoot;
  item: Item;
  event: TaskEvent;
}
export type TaskRecordKind = keyof TaskRecords;

/** Validate the record and return its canonical bytes and CID. */
export function encodeTaskRecord<K extends TaskRecordKind>(
  kind: K, record: TaskRecords[K],
): { cid: string; bytes: Uint8Array };

/** Verify the bytes against the link and decode the named schema. */
export function decodeTaskRecord<K extends TaskRecordKind>(
  kind: K, cid: string, bytes: Uint8Array,
): TaskRecords[K];
