using System.Windows;
using System.Windows.Threading;
using BlankOnLabs.Core.Connection;
using BlankOnLabs.ViewModels;
using Wpf.Ui.Appearance;

namespace BlankOnLabs;

public partial class App : Application
{
    protected override void OnStartup(StartupEventArgs e)
    {
        base.OnStartup(e);
        DispatcherUnhandledException += OnUnhandled;

        // Light or dark like Windows, with its accent colour.
        ApplicationThemeManager.ApplySystemTheme(true);

        var store = FileConnectionStore.ForCurrentUser();
        var main = new MainViewModel(store);
        var window = new MainWindow(main);
        MainWindow = window;
        window.Show();
        SystemThemeWatcher.Watch(window);

        // A connection file given on the command line (double-click on a
        // .blankonlabs file, if the installer associates it) is imported.
        var file = e.Args.FirstOrDefault(a => a.EndsWith(ConnectionFile.Extension, StringComparison.OrdinalIgnoreCase));
        main.Start(file);
    }

    private static void OnUnhandled(object sender, DispatcherUnhandledExceptionEventArgs e)
    {
        // Keep running: show it rather than vanish.
        MessageBox.Show(e.Exception.ToString(), "BlankOn Labs: something went wrong", MessageBoxButton.OK, MessageBoxImage.Warning);
        e.Handled = true;
    }
}
