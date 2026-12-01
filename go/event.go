package gpubackend

// inputEvent 是 Rust → Go 的事件 wire 结构（与 Rust protocol::InputEvent 对齐）。
type inputEvent struct {
	Kind       string  `json:"kind"`
	NodeID     string  `json:"node_id"`
	Event      string  `json:"event"`
	Text       string  `json:"text"`
	X          float32 `json:"x"`
	Y          float32 `json:"y"`
	Mods       string  `json:"mods"`
	Value      string  `json:"value"`
	ScrollTop  float32 `json:"scroll_top"`
	ScrollLeft float32 `json:"scroll_left"`
	Width      float32 `json:"width"`
	Height     float32 `json:"height"`

	DeltaX             float32 `json:"delta_x"`
	DeltaY             float32 `json:"delta_y"`
	DeltaMode          int     `json:"delta_mode"`
	Code               string  `json:"code"`
	Repeat             bool    `json:"repeat"`
	Detail             int     `json:"detail"`
	Buttons            int     `json:"buttons"`
	RelatedTarget      string  `json:"related_target"`
	PointerID          int     `json:"pointer_id"`
	PointerType        string  `json:"pointer_type"`
	Pressure           float32 `json:"pressure"`
	IsPrimary          bool    `json:"is_primary"`
	InputType          string  `json:"input_type"`
	Data               string  `json:"data"`
	Checked            bool    `json:"checked"`
	TouchesJSON        string  `json:"touches_json"`
	ChangedTouchesJSON string  `json:"changed_touches_json"`

	DataTransfer    string  `json:"data_transfer"`
	AnimationName   string  `json:"animation_name"`
	PropertyName    string  `json:"property_name"`
	ElapsedTime     float32 `json:"elapsed_time"`
	PseudoElement   string  `json:"pseudo_element"`
	VisibilityState string  `json:"visibility_state"`
	Persisted       bool    `json:"persisted"`
	CurrentTime     float32 `json:"current_time"`
	Duration        float32 `json:"duration"`
	Volume          float32 `json:"volume"`
	Muted           bool    `json:"muted"`
	ClipboardData   string  `json:"clipboard_data"`
	CompositionData string  `json:"composition_data"`
}

func (ev inputEvent) toPublic() InputEvent {
	return InputEvent{
		Kind: ev.Kind, NodeID: ev.NodeID, Event: ev.Event,
		Text: ev.Text, X: ev.X, Y: ev.Y, Mods: ev.Mods,
		Value: ev.Value, ScrollTop: ev.ScrollTop, ScrollLeft: ev.ScrollLeft,
		Width: ev.Width, Height: ev.Height,
		DeltaX: ev.DeltaX, DeltaY: ev.DeltaY, DeltaMode: ev.DeltaMode,
		Code: ev.Code, Repeat: ev.Repeat, Detail: ev.Detail, Buttons: ev.Buttons,
		RelatedTarget: ev.RelatedTarget, PointerID: ev.PointerID, PointerType: ev.PointerType,
		Pressure: ev.Pressure, IsPrimary: ev.IsPrimary,
		InputType: ev.InputType, Data: ev.Data, Checked: ev.Checked,
		TouchesJSON: ev.TouchesJSON, ChangedTouchesJSON: ev.ChangedTouchesJSON,
		DataTransfer: ev.DataTransfer, AnimationName: ev.AnimationName,
		PropertyName: ev.PropertyName, ElapsedTime: ev.ElapsedTime, PseudoElement: ev.PseudoElement,
		VisibilityState: ev.VisibilityState, Persisted: ev.Persisted,
		CurrentTime: ev.CurrentTime, Duration: ev.Duration, Volume: ev.Volume, Muted: ev.Muted,
		ClipboardData: ev.ClipboardData, CompositionData: ev.CompositionData,
	}
}
