using System.Windows;
using BlankOnLabs.Dialogs;
using BlankOnLabs.ViewModels;
using BlankOnLabs.Views;
using Wpf.Ui.Abstractions;
using Wpf.Ui.Controls;

namespace BlankOnLabs;

public partial class MainWindow : FluentWindow
{
    public MainWindow(MainViewModel main)
    {
        InitializeComponent();
        DataContext = main;
        main.Ui = new WindowUi(this, Snackbars, DialogHost);

        // The pages exist once; the NavigationView asks for them by type.
        Nav.SetPageProviderService(new Pages(new Dictionary<Type, FrameworkElement>
        {
            [typeof(ComputersPage)] = new ComputersPage { DataContext = main.Computers },
            [typeof(VmsPage)] = new VmsPage { DataContext = main.Vms },
            [typeof(JobsPage)] = new JobsPage { DataContext = main.Jobs },
            [typeof(ConnectionPage)] = new ConnectionPage { DataContext = main },
            [typeof(AboutPage)] = new AboutPage(),
        }));
        // The NavigationView builds its template only once it is visible:
        // go to the first page when the window first shows it.
        var navigated = false;
        void NavigateOnce()
        {
            if (!navigated && main.IsReady && IsLoaded)
            {
                navigated = true;
                Dispatcher.BeginInvoke(() => Nav.Navigate(typeof(ComputersPage)), System.Windows.Threading.DispatcherPriority.Loaded);
            }
        }
        main.PropertyChanged += (_, e) =>
        {
            if (e.PropertyName == nameof(MainViewModel.IsReady))
            {
                NavigateOnce();
            }
        };
        Loaded += (_, _) => NavigateOnce();
    }

    private sealed class Pages(Dictionary<Type, FrameworkElement> pages) : INavigationViewPageProvider
    {
        public object? GetPage(Type pageType) => pages.GetValueOrDefault(pageType);
    }
}
