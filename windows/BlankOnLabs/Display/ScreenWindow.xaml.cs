using System.Windows;
using Blankonlabs.V1;
using BlankOnLabs.Core;
using BlankOnLabs.Dialogs;
using BlankOnLabs.ViewModels;
using Wpf.Ui.Controls;
using VmAction = Blankonlabs.V1.VmActionRequest.Types.Action;

namespace BlankOnLabs.Display;

/// <summary>A VM's screen window (crates/gui/src/vms.rs, <c>open_screen</c>).</summary>
public partial class ScreenWindow : FluentWindow
{
    private readonly MainViewModel _main;
    private readonly string _vm;
    private readonly WindowUi _ui;

    public ScreenWindow(MainViewModel main, string vm)
    {
        InitializeComponent();
        _main = main;
        _vm = vm;
        _ui = new WindowUi(this, Snackbars, DialogHost);
        Title = $"{vm} — BlankOn Labs";
        TitleBar.Title = Title;
        View.Closed += OnSessionClosed;
        Deactivated += (_, _) => View.ReleaseAll();
        Closed += (_, _) => View.Disconnect();
        Loaded += (_, _) => _ = ConnectAsync(start: false);
    }

    private void ShowStatus(string title, string text, bool busy, bool button)
    {
        View.Visibility = Visibility.Collapsed;
        StatusPanel.Visibility = Visibility.Visible;
        StatusTitle.Text = title;
        StatusText.Text = text;
        Spinner.Visibility = busy ? Visibility.Visible : Visibility.Collapsed;
        ConnectButton.Visibility = button ? Visibility.Visible : Visibility.Collapsed;
    }

    private async Task ConnectAsync(bool start)
    {
        ShowStatus("Connecting…", "", busy: true, button: false);
        var c = _main.Client;
        if (c is null)
        {
            ShowStatus($"{_vm} Isn’t Running", "Not connected to the master.", busy: false, button: true);
            return;
        }
        try
        {
            if (start && (await c.VmsAsync()).Any(v => v.Name == _vm && v.State == VmState.Off))
            {
                await c.VmActionAsync(_vm, VmAction.Start);
            }
            var stream = await c.VmDisplayAsync(_vm);
            View.Connect(stream);
            StatusPanel.Visibility = Visibility.Collapsed;
            View.Visibility = Visibility.Visible;
            View.Focus();
        }
        catch (MasterException e)
        {
            ShowStatus($"{_vm} Isn’t Running", e.Message, busy: false, button: true);
        }
    }

    private void OnSessionClosed(string? error)
    {
        if (!IsLoaded)
        {
            return;
        }
        ShowStatus($"{_vm} Is Off", error ?? "", busy: false, button: true);
    }

    private void OnStartAndConnect(object sender, RoutedEventArgs e) => _ = ConnectAsync(start: true);

    private void OnCtrlAltDel(object sender, RoutedEventArgs e)
    {
        View.SendCtrlAltDel();
        View.Focus();
    }

    private void OnShutDown(object sender, RoutedEventArgs e) =>
        _ = _main.Vms.ActionAsync(_vm, VmAction.Shutdown, "Couldn’t shut down");

    private void OnForceOff(object sender, RoutedEventArgs e) => _ = _main.Vms.ForceOffAsync(_vm, _ui);

    private void OnSnapshot(object sender, RoutedEventArgs e) => _ = _main.Vms.TakeSnapshotAsync(_vm, _ui);
}
