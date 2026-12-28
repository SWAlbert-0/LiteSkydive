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
  provider: string;
  workspaceId: string;
  apiHost: string;
  openaiCompatibleBase: string;
  apiKey: string;
  providers: ProviderProfile[];
  executionEngine: "realtime_stream" | "http_vlm" | string;
  realtimeProvider: string;
  realtimeModel: string;
  realtimeVoice: string;
  plannerEnabled: boolean;
  visionEnabled: boolean;
  autoLearning: boolean;
  voiceDisabled: boolean;
  muteVoice: boolean;
  fastEyeProvider: string;
  fastEyeModel: string;
  deepPlannerProvider: string;
  deepPlannerModel: string;
  speedTier: "eco" | "balanced" | "fastest" | string;

  idleFps: number;
  activeFps: number;
  captureMaxWidth: number;
  excludeOverlayFromCapture: boolean;
  captureMonitor?: string;

  wakeShortcut: string;
  doubleEscEmergencyStop: boolean;
  physicalMouseOverride: boolean;
  takeoverIdleMs: number;
  vadMode: "semantic_vad" | "server_vad" | string;

  cursorColor: string;
  showEdgeGlow: boolean;
  showSubtitles: boolean;
  overlayOpacity: number;

  confirmSendMessage: boolean;
  confirmDeleteFile: boolean;
  confirmPayment: boolean;
  confirmTerminalCmd: boolean;
  privacyBlacklist: string[];
}

export interface ActionConfirmation {
  id: string;
  title: string;
  detail: string;
  riskLevel: "high" | "medium" | string;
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
  stopGeneration: number;
  pauseReason: "typing" | "voice" | "mouse" | "manual" | null;
  voiceActive: boolean;
  commandBarOpen: boolean;
  isElevated: boolean;
  restrictedInput: boolean;
  mode: "agent" | "guide" | string;
  privacyShield: boolean;
  currentTask: string | null;
  lastOutcome?: string | null;
  statusMessage: string;
  lastSteps: TaskStepLog[];
  pendingConfirmation: ActionConfirmation | null;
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
  mode: string;
  cursorX: number | null;
  cursorY: number | null;
  cursorTrail?: CursorTrail | null;
  clickRipple: boolean;
  highlightBox: HighlightBox | null;
  subtitle: string | null;
  cursorColor: string;
  showEdgeGlow: boolean;
  showSubtitles: boolean;
  opacity: number;
}

export interface ConnectionTestResult {
  ok: boolean;
  latencyMs: number;
  modelsCount: number;
  models: string[];
  hasRealtimeOmni: boolean;
  hasFastEye: boolean;
  hasDeepPlanner: boolean;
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
  screenX?: number;
  screenY?: number;
  screenWidth: number;
  screenHeight: number;
  outputWidth: number;
  outputHeight: number;
  captureMs: number;
  encodeMs: number;
  dataUrl: string;
}

export interface HookSignal {
  kind: string;
  detail: string;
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
  recentTasks: TaskUsageRecord[];
}
