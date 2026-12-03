# A window of another process for tests/focus_free.rs. It opens behind every
# other window without activating, and its "Status" label says what happened.
param([string]$Title)

Add-Type -ReferencedAssemblies System.Windows.Forms, System.Drawing -TypeDefinition @'
using System;
using System.Drawing;
using System.Runtime.InteropServices;
using System.Windows.Forms;

public class FocusFreeForm : Form {
    [DllImport("user32.dll")]
    static extern bool SetWindowPos(IntPtr window, IntPtr after, int x, int y, int cx, int cy, uint flags);

    readonly Label status = new Label { Text = "ready", AutoSize = true };
    readonly FlowLayoutPanel panel = new FlowLayoutPanel { Dock = DockStyle.Fill, AutoScroll = false };
    Button rebuilt;
    int presses;

    protected override bool ShowWithoutActivation { get { return true; } }

    public FocusFreeForm(string title) {
        Text = title;
        StartPosition = FormStartPosition.Manual;
        Bounds = new Rectangle(60, 60, 900, 620);
        Controls.Add(panel);
        panel.Controls.Add(status);
        Press("Press", delegate { status.Text = "pressed " + (++presses); });
        Press("Ask", delegate { Ask(); });
        Press("Ask later", delegate { After(400, Ask); });
        Press("Slow", delegate { After(700, delegate { status.Text = "slow done"; }); });
        Button late = Press("Late", delegate { status.Text = "late pressed"; });
        late.Enabled = false;
        Press("Enable late", delegate { After(400, delegate { late.Enabled = true; }); });
        Press("Rebuild", delegate { Rebuild(); status.Text = "rebuilt"; });
        Press("Twin", delegate { status.Text = "twin 1"; });
        Press("Twin", delegate { status.Text = "twin 2"; });

        CheckBox check = new CheckBox { Text = "Check", AutoSize = true };
        check.CheckedChanged += delegate { status.Text = "check " + check.Checked; };
        panel.Controls.Add(check);
        CheckBox three = new CheckBox { Text = "Three", AutoSize = true, ThreeState = true };
        panel.Controls.Add(three);

        TextBox one = Field("One", false);
        one.TextChanged += delegate { status.Text = "one modified=" + one.Modified; };
        Field("Many", true);
        TextBox secret = Field("Secret", false);
        secret.UseSystemPasswordChar = true;
        TextBox limited = Field("Limited", false);
        limited.MaxLength = 3;
        TextBox fixedText = Field("Fixed", false);
        fixedText.Text = "fixed";
        fixedText.ReadOnly = true;

        ListBox list = new ListBox {
            AccessibleName = "Items", SelectionMode = SelectionMode.MultiExtended, Size = new Size(140, 90)
        };
        for (int i = 1; i <= 60; i++) list.Items.Add("item " + i);
        list.SelectedIndexChanged += delegate { status.Text = "items " + list.SelectedItems.Count; };
        panel.Controls.Add(list);

        ComboBox combo = new ComboBox { AccessibleName = "Combo", DropDownStyle = ComboBoxStyle.DropDownList };
        combo.Items.AddRange(new object[] { "red", "green", "blue" });
        combo.SelectedIndexChanged += delegate { status.Text = "combo " + combo.SelectedItem; };
        panel.Controls.Add(combo);

        TreeView tree = new TreeView { Size = new Size(140, 90) };
        tree.Nodes.Add("parent").Nodes.Add("child");
        tree.AfterSelect += delegate(object sender, TreeViewEventArgs e) { status.Text = "tree " + e.Node.Text; };
        panel.Controls.Add(tree);

        TabControl tabs = new TabControl { Size = new Size(180, 90) };
        tabs.TabPages.Add("Tab one");
        tabs.TabPages.Add("Tab two");
        tabs.SelectedIndexChanged += delegate { status.Text = "tab " + tabs.SelectedIndex; };
        panel.Controls.Add(tabs);

        ListView rows = new ListView { View = View.Details, Size = new Size(160, 90) };
        rows.Columns.Add("Name");
        rows.Items.Add("row one");
        rows.Items.Add("row two");
        rows.SelectedIndexChanged += delegate { status.Text = "rows " + rows.SelectedItems.Count; };
        panel.Controls.Add(rows);

        RadioButton left = new RadioButton { Text = "Left", AutoSize = true, Checked = true };
        RadioButton right = new RadioButton { Text = "Right", AutoSize = true };
        right.CheckedChanged += delegate { status.Text = "right " + right.Checked; };
        panel.Controls.Add(left);
        panel.Controls.Add(right);

        MenuStrip menu = new MenuStrip();
        ToolStripMenuItem file = new ToolStripMenuItem("File");
        file.DropDownItems.Add("Open thing", null, delegate { status.Text = "menu open"; });
        menu.Items.Add(file);
        Controls.Add(menu);
        Rebuild();
    }

    protected override void OnShown(EventArgs e) {
        base.OnShown(e);
        SetWindowPos(Handle, new IntPtr(1), 0, 0, 0, 0, 0x13);
    }

    Button Press(string name, EventHandler pressed) {
        Button button = new Button { Text = name, AutoSize = true };
        button.Click += pressed;
        panel.Controls.Add(button);
        return button;
    }

    TextBox Field(string name, bool multiline) {
        TextBox box = new TextBox { AccessibleName = name, Multiline = multiline, Width = 140 };
        if (multiline) box.Height = 60;
        panel.Controls.Add(box);
        return box;
    }

    void Rebuild() {
        if (rebuilt != null) { panel.Controls.Remove(rebuilt); rebuilt.Dispose(); }
        rebuilt = Press("Rebuilt", delegate { status.Text = "rebuilt pressed"; });
    }

    void After(int milliseconds, Action action) {
        Timer timer = new Timer { Interval = milliseconds };
        timer.Tick += delegate { timer.Stop(); timer.Dispose(); action(); };
        timer.Start();
    }

    void Ask() {
        using (Form dialog = new Form { Text = Text + " Dialog", Size = new Size(260, 140), StartPosition = FormStartPosition.CenterParent }) {
            Button ok = new Button { Text = "Accept", DialogResult = DialogResult.OK };
            dialog.Controls.Add(ok);
            dialog.Shown += delegate { dialog.Activate(); };
            status.Text = "asking";
            status.Text = "answered " + dialog.ShowDialog(this);
        }
    }
}
'@

[System.Windows.Forms.Application]::EnableVisualStyles()
[System.Windows.Forms.Application]::Run((New-Object FocusFreeForm $Title))
