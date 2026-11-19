using Microsoft.AspNetCore.Mvc;
using VendorSmart.Core.Administration.UseCases.ServiceCategory;
using VendorSmart.Core.Common.Api.Views;

namespace VendorSmart.Core.Administration.Endpoints;

[ApiController]
[Route("api/v1/administration/service-category")]
[Route("api/v1/administration/service-categories")]
public class ServiceCategoriesController(IServiceCategoryService service) : ControllerBase
{
    private readonly IServiceCategoryService _service = service;

    [HttpGet("lookup")]
    [ProducesResponseType(typeof(Page<ServiceCategoryLookupView>), 200)]
    public async Task<VsApiResult<Page<ServiceCategoryLookupView>>> Get([FromQuery] ServiceCategorySearchParameters searchParams)
    {
        return await _service.GetServiceCategory(searchParams);
    }

}
