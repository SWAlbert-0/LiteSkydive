export interface ProviderProfile {
  id: string;
  name: string;
  apiBase: string;
  wsHost: string;
  apiKey: string;
  workspaceId: string;
  cachedModels: string[];
}

export interface AppConfig {
  providers: ProviderProfile[];

  controllerProvider: string;
  controllerModel: string;
  plannerEnabled: boolean;
  plannerProvider: string;
  plannerModel: string;
  autoLearning: boolean;

  captureMonitor: string;
  captureMaxWidth: number;
  idleFps: number;
  activeFps: number;
  excludeOverlayFromCapture: boolean;

  wakeShortcut: string;
  doubleEscEmergencyStop: boolean;
  physicalMouseOverride: boolean;
  takeoverIdleMs: number;

  cursorColor: string;
  showEdgeGlow: boolean;
  showSubtitles: boolean;
  subtitlePosition?: "below_pill" | "screen_bottom" | string;
  overlayOpacity: number;
  cursorPreviewMode: "sync_parallel" | "visual_lead" | string;

  pillMaxWidth?: number;
  pillMaxLines?: number;
  answerFontColor?: string;
  answerBgMode?: "glass" | "transparent" | string;

  confirmSendMessage: boolean;
  confirmDeleteFile: boolean;
  confirmPayment: boolean;
  confirmTerminalCmd: boolean;
  privacyBlacklist: string[];
  maxStepsPerTask: number;
  maxTaskCostCny: number;
  maxDailyCostCny: number;

  traceRecordingEnabled: boolean;
  maxStoredTraces: number;
}

export interface UserPromptOption {
  id: string;
  label: string;
  style?: "primary" | "secondary" | "danger" | string;
}

export interface UserPromptCard {
  id: string;
  kind: "confirmation" | "privacy" | "content_filter" | "budget" | "ask_user" | string;
  title: string;
  detail: string;
  riskLevel: "high" | "medium" | "info" | string;
  options: UserPromptOption[];
}

export interface TaskStepLog {
  step: number;
  action: string;
  reason: string;
  latencyMs: number;
  status: string;
}

export interface RuntimeState {
  active: boolean;
  taskId: number | null;
  revision: number;
  stopGeneration: number;
  pauseReason:
    | "typing"
    | "mouse"
    | "manual"
    | "privacy"
    | "confirmation"
    | "content_filter"
    | "budget"
    | null;
  commandBarOpen: boolean;
  isElevated: boolean;
  restrictedInput: boolean;
  privacyShield: boolean;
  currentTask: string | null;
  lastOutcome: "completed" | "failed" | "stopped" | "blocked" | null;
  statusMessage: string;
  plannerWaitMessage: string | null;
  lastSteps: TaskStepLog[];
  pendingPrompt: UserPromptCard | null;
}

export interface HighlightBox {
  x: number;
  y: number;
  width: number;
  height: number;
  label: string;
}

export interface CursorTrail {
  id: number;
  fromX: number;
  fromY: number;
  ctrlX: number;
  ctrlY: number;
  toX: number;
  toY: number;
  durationMs: number;
}

export interface OverlayDirective {
  active: boolean;
  cursorX: number | null;
  cursorY: number | null;
  cursorTrail?: CursorTrail | null;
  clickRipple: boolean;
  highlightBox: HighlightBox | null;
  subtitle: string | null;
  cursorColor: string;
  showEdgeGlow: boolean;
  showSubtitles: boolean;
  subtitlePosition?: "below_pill" | "screen_bottom" | string;
  opacity: number;
}

export interface PointerTrailPayload {
  trail: CursorTrail;
  clickRipple: boolean;
}

export interface ConnectionTestResult {
  ok: boolean;
  latencyMs: number;
  modelsCount: number;
  models: string[];
  message: string;
}

export interface MonitorInfo {
  index: number;
  name: string;
  isPrimary: boolean;
  x: number;
  y: number;
  width: number;
  height: number;
}

export interface CaptureResult {
  screenX: number;
  screenY: number;
  screenWidth: number;
  screenHeight: number;
  outputWidth: number;
  outputHeight: number;
  captureMs: number;
  encodeMs: number;
  backend: string;
  dataUrl: string;
}

export interface HookSignal {
  kind: string;
  detail: string;
}

export interface HookStatusSnapshot {
  keyboardRegistered: boolean;
  mouseRegistered: boolean;
  escPresses: number;
  escPairs: number;
  escPolled: number;
  escHandled: number;
  moveReceipts: number;
  clickReceipts: number;
}

export interface ModelUsageBucket {
  priceKnown: boolean;
  providerId: string;
  model: string;
  calls: number;
  inputTokens: number;
  outputTokens: number;
  totalTokens: number;
  estimatedCostCny: number;
}

export interface TaskUsageRecord {
  accounting?: { unknownCalls: number };
  timestamp: number;
  date: string;
  task: string;
  engine: string;
  steps: number;
  inputTokens: number;
  outputTokens: number;
  totalTokens: number;
  estimatedCostCny: number;
}

export interface CategoryUsageBucket {
  category: "controller" | "planner" | "learning" | string;
  calls: number;
  inputTokens: number;
  outputTokens: number;
  totalTokens: number;
  estimatedCostCny: number;
}

export interface UsageStatsSnapshot {
  todayDate: string;
  todayInputTokens: number;
  todayOutputTokens: number;
  todayTotalTokens: number;
  todayCostCny: number;
  totalCalls: number;
  totalInputTokens: number;
  totalOutputTokens: number;
  totalTokens: number;
  totalCostCny: number;
  byModel: ModelUsageBucket[];
  byCategory?: CategoryUsageBucket[];
  recentTasks: TaskUsageRecord[];
}

export interface UserPreference {
  id: string;
  content: string;
  source?: string;
  status?: string;
  userLocked?: boolean;
  evidenceSummary?: string;
  createdAt?: number;
  updatedAt?: number;
  lastUsedAt?: number;
  lastVerifiedAt?: number;
}

export interface ExperienceItem {
  id: string;
  content: string;
  precondition?: string;
  expectedSignal?: string;
  source?: string;
  status?: "candidate" | "verified" | "stable" | "demoted" | "quarantined" | string;
  userLocked?: boolean;
  evidenceSummary?: string;
  evidenceTaskIds?: string[];
  successCount?: number;
  failCount?: number;
  consecutiveFails?: number;
  createdAt?: number;
  updatedAt?: number;
  lastUsedAt?: number;
  lastVerifiedAt?: number;
  previousContent?: string;
  previousPrecondition?: string;
  autoUpdatedAt?: number;
}

export interface MemoryOverview {
  lastDreamAt: number;
  dirtyAppCount: number;
  preferenceCount: number;
  appCount: number;
  workflowCount: number;
}

export interface OrganizeResult {
  ok: boolean;
  changes: number;
  message: string;
}

export interface AnswerCardPayload {
  visible: boolean;
  title: string;
  content: string;
  fontColor: string;
  bgMode: "glass" | "transparent" | string;
  updatedAt: number;
}
