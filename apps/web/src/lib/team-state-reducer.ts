/**
 * Unified state management for Agent Teams using useReducer
 *
 * Benefits:
 * - Centralized state management
 * - Batch updates (single re-render)
 * - Clear action types
 * - Easier to debug
 * - Time-travel debugging ready
 */

import type { AgentTeam, AgentTeamSummary, ModelRef } from '@wuming/protocol';

export interface TeamState {
	// Team data
	projectTeams: AgentTeamSummary[];
	live: AgentTeam | null | undefined;

	// History/playback
	frame: AgentTeam | null;
	revision: number | undefined;
	playing: boolean;
	speed: number;
	historyOpen: boolean;

	// Selection
	selectedMember: string | undefined;
	selected: string | undefined;

	// Filters
	query: string;
	messageMember: string;
	importantOnly: boolean;
	rawMessages: boolean;

	// View
	view: 'lanes' | 'list';
	mobilePanel: 'flow' | 'messages';
	mailWidth: number;

	// UI state
	settingsOpen: boolean;
	error: string;
	busy: boolean;

	// Model choices
	choices: Record<string, ModelRef>;

	// Message composition
	recipient: string;
	message: string;
}

export const initialTeamState: TeamState = {
	projectTeams: [],
	live: undefined,
	frame: null,
	revision: undefined,
	playing: false,
	speed: 1,
	historyOpen: false,
	selectedMember: undefined,
	selected: undefined,
	query: '',
	messageMember: '',
	importantOnly: false,
	rawMessages: false,
	view: 'lanes',
	mobilePanel: 'flow',
	mailWidth: 32,
	settingsOpen: false,
	error: '',
	busy: false,
	choices: {},
	recipient: 'lead',
	message: '',
};

export type TeamAction =
	// Team data actions
	| { type: 'SET_PROJECT_TEAMS'; payload: AgentTeamSummary[] }
	| { type: 'SET_LIVE'; payload: AgentTeam | null | undefined }
	| { type: 'UPDATE_LIVE'; payload: Partial<AgentTeam> }

	// History actions
	| { type: 'SET_FRAME'; payload: AgentTeam | null }
	| { type: 'SET_REVISION'; payload: number | undefined }
	| { type: 'SET_PLAYING'; payload: boolean }
	| { type: 'SET_SPEED'; payload: number }
	| { type: 'TOGGLE_HISTORY' }
	| { type: 'CLOSE_HISTORY' }
	| { type: 'RESET_HISTORY' }

	// Selection actions
	| { type: 'SELECT_MEMBER'; payload: string | undefined }
	| { type: 'SELECT_TASK'; payload: string | undefined }
	| { type: 'SELECT_TASK_AND_SWITCH_PANEL'; payload: { taskId: string; panel: 'messages' } }

	// Filter actions
	| { type: 'SET_QUERY'; payload: string }
	| { type: 'SET_MESSAGE_MEMBER'; payload: string }
	| { type: 'TOGGLE_IMPORTANT_ONLY' }
	| { type: 'TOGGLE_RAW_MESSAGES' }
	| { type: 'CLEAR_FILTERS' }

	// View actions
	| { type: 'SET_VIEW'; payload: 'lanes' | 'list' }
	| { type: 'SET_MOBILE_PANEL'; payload: 'flow' | 'messages' }
	| { type: 'SET_MAIL_WIDTH'; payload: number }

	// UI actions
	| { type: 'TOGGLE_SETTINGS' }
	| { type: 'SET_ERROR'; payload: string }
	| { type: 'CLEAR_ERROR' }
	| { type: 'SET_BUSY'; payload: boolean }

	// Model actions
	| { type: 'SET_MODEL_CHOICE'; payload: { memberId: string; model: ModelRef } }
	| { type: 'CLEAR_CHOICES' }

	// Message actions
	| { type: 'SET_RECIPIENT'; payload: string }
	| { type: 'SET_MESSAGE'; payload: string }
	| { type: 'CLEAR_MESSAGE' }

	// Batch actions (multiple updates in one render)
	| { type: 'SWITCH_TEAM'; payload: { live?: AgentTeam | null } }
	| { type: 'RESET_ALL' };

export function teamReducer(state: TeamState, action: TeamAction): TeamState {
	switch (action.type) {
		// Team data
		case 'SET_PROJECT_TEAMS':
			return { ...state, projectTeams: action.payload };

		case 'SET_LIVE':
			return { ...state, live: action.payload };

		case 'UPDATE_LIVE':
			return {
				...state,
				live: state.live ? { ...state.live, ...action.payload } : state.live,
			};

		// History
		case 'SET_FRAME':
			return { ...state, frame: action.payload };

		case 'SET_REVISION':
			return { ...state, revision: action.payload };

		case 'SET_PLAYING':
			return { ...state, playing: action.payload };

		case 'SET_SPEED':
			return { ...state, speed: action.payload };

		case 'TOGGLE_HISTORY':
			return { ...state, historyOpen: !state.historyOpen };

		case 'CLOSE_HISTORY':
			return { ...state, historyOpen: false };

		case 'RESET_HISTORY':
			return {
				...state,
				frame: null,
				revision: undefined,
				playing: false,
				historyOpen: false,
			};

		// Selection
		case 'SELECT_MEMBER':
			return { ...state, selectedMember: action.payload };

		case 'SELECT_TASK':
			return { ...state, selected: action.payload };

		case 'SELECT_TASK_AND_SWITCH_PANEL':
			return {
				...state,
				selected: action.payload.taskId,
				selectedMember: undefined,
				mobilePanel: action.payload.panel,
			};

		// Filters
		case 'SET_QUERY':
			return { ...state, query: action.payload };

		case 'SET_MESSAGE_MEMBER':
			return { ...state, messageMember: action.payload };

		case 'TOGGLE_IMPORTANT_ONLY':
			return { ...state, importantOnly: !state.importantOnly };

		case 'TOGGLE_RAW_MESSAGES':
			return { ...state, rawMessages: !state.rawMessages };

		case 'CLEAR_FILTERS':
			return {
				...state,
				query: '',
				messageMember: '',
				importantOnly: false,
				rawMessages: false,
			};

		// View
		case 'SET_VIEW':
			return { ...state, view: action.payload };

		case 'SET_MOBILE_PANEL':
			return { ...state, mobilePanel: action.payload };

		case 'SET_MAIL_WIDTH':
			return { ...state, mailWidth: action.payload };

		// UI
		case 'TOGGLE_SETTINGS':
			return { ...state, settingsOpen: !state.settingsOpen };

		case 'SET_ERROR':
			return { ...state, error: action.payload };

		case 'CLEAR_ERROR':
			return { ...state, error: '' };

		case 'SET_BUSY':
			return { ...state, busy: action.payload };

		// Models
		case 'SET_MODEL_CHOICE':
			return {
				...state,
				choices: {
					...state.choices,
					[action.payload.memberId]: action.payload.model,
				},
			};

		case 'CLEAR_CHOICES':
			return { ...state, choices: {} };

		// Messages
		case 'SET_RECIPIENT':
			return { ...state, recipient: action.payload };

		case 'SET_MESSAGE':
			return { ...state, message: action.payload };

		case 'CLEAR_MESSAGE':
			return { ...state, message: '' };

		// Batch actions
		case 'SWITCH_TEAM':
			return {
				...state,
				live: action.payload.live,
				frame: null,
				revision: undefined,
				playing: false,
				selectedMember: undefined,
				selected: undefined,
				recipient: 'lead',
				message: '',
				error: '',
				settingsOpen: false,
				choices: {},
				messageMember: '',
				query: '',
			};

		case 'RESET_ALL':
			return initialTeamState;

		default:
			return state;
	}
}

/**
 * Example usage:
 *
 * const [state, dispatch] = useReducer(teamReducer, initialTeamState);
 *
 * // Switch team (batch update - single render)
 * dispatch({ type: 'SWITCH_TEAM', payload: { live: newTeam } });
 *
 * // Individual updates
 * dispatch({ type: 'SET_QUERY', payload: 'search term' });
 * dispatch({ type: 'TOGGLE_IMPORTANT_ONLY' });
 *
 * // Select task and switch panel (batch)
 * dispatch({
 *   type: 'SELECT_TASK_AND_SWITCH_PANEL',
 *   payload: { taskId: '123', panel: 'messages' }
 * });
 */
