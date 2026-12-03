# A small window above all others that takes clicks without becoming active,
# like the floating button of a resident program. Closes when stdin ends.
param([int]$X, [int]$Y, [int]$Size)
Add-Type -WarningAction SilentlyContinue -ReferencedAssemblies System.Windows.Forms, System.Drawing -TypeDefinition @'
using System.Drawing;
using System.Windows.Forms;
public class FloatingButton : Form {
    public FloatingButton(int x, int y, int size) {
        FormBorderStyle = FormBorderStyle.None;
        StartPosition = FormStartPosition.Manual;
        ShowInTaskbar = false;
        BackColor = Color.SteelBlue;
        Bounds = new Rectangle(x, y, size, size);
    }
    protected override bool ShowWithoutActivation { get { return true; } }
    protected override CreateParams CreateParams {
        get {
            CreateParams p = base.CreateParams;
            p.ExStyle |= 0x08000000 | 0x00000008 | 0x00000080; // NOACTIVATE, TOPMOST, TOOLWINDOW
            return p;
        }
    }
    protected override void WndProc(ref Message m) {
        if (m.Msg == 0x21) { m.Result = (System.IntPtr)3; return; } // MA_NOACTIVATE
        base.WndProc(ref m);
    }
}
'@
$form = New-Object FloatingButton $X, $Y, $Size
$form.Add_Shown({ [Console]::Out.WriteLine('shown') })
$timer = New-Object System.Windows.Forms.Timer
$timer.Interval = 100
$read = [Console]::OpenStandardInput().ReadAsync((New-Object byte[] 1), 0, 1)
$timer.Add_Tick({ if ($read.IsCompleted) { $form.Close() } })
$timer.Start()
[System.Windows.Forms.Application]::Run($form)
